use crate::common::lock::{
    PyMappedRwLockReadGuard, PyMappedRwLockWriteGuard, PyRwLockReadGuard, PyRwLockWriteGuard,
};
use crate::{
    AsObject, Py, PyObject, PyObjectRef, PyPayload, PyRef, PyResult, VirtualMachine,
    builtins::{PyInt, PyStr, PyStrInterned, PyType, PyTypeRef},
    bytecode::ComparisonOperator,
    common::hash::{PyHash, fix_sentinel, hash_bigint},
    convert::ToPyObject,
    function::{
        Callee, Either, FromArgs, FuncArgs, ItemDoc, PyComparisonValue, PyMethodDef, PySetterValue,
    },
    protocol::{
        BufferFlags, PyBuffer, PyIterReturn, PyMapping, PyMappingMethods, PyMappingSlots, PyNumber,
        PyNumberMethods, PyNumberSlots, PySequence, PySequenceMethods, PySequenceSlots,
    },
    types::c_slots::{CSlots, CSlotsPtr, StaticCSlots, is_c_trampoline},
    types::slot_defs::{SlotAccessor, find_slot_defs_by_name},
    vm::Context,
};
use core::{any::Any, any::TypeId, borrow::Borrow, cmp::Ordering, ops::Deref};
use crossbeam_utils::atomic::AtomicCell;
use num_traits::{Signed, ToPrimitive};
use rustpython_common::wtf8::Wtf8Buf;
use rustpython_common::wtf8::wtf8_concat;

/// Predicate used by [`PyTypeSlots::del_needed`].
pub type DelNeededFunc = fn(&PyObject) -> bool;

/// Type-erased storage for extension module data attached to heap types.
pub struct TypeDataSlot {
    // PyObject_GetTypeData
    type_id: TypeId,
    data: Box<dyn Any + Send + Sync>,
    traverse: Option<fn(&dyn Any, &mut crate::object::TraverseFn<'_>)>,
    clear: Option<fn(&mut dyn Any, &mut Vec<PyObjectRef>)>,
}

impl TypeDataSlot {
    /// Create a new type data slot with the given data.
    pub fn new<T: Any + Send + Sync + 'static>(data: T) -> Self {
        Self {
            type_id: TypeId::of::<T>(),
            data: Box::new(data),
            traverse: None,
            clear: None,
        }
    }

    /// Create extension storage whose Python references participate in GC.
    pub fn new_traced<T: Any + Send + Sync + crate::object::Traverse>(data: T) -> Self {
        let mut slot = Self::new(data);
        slot.traverse = Some(|data, tracer| data.downcast_ref::<T>().unwrap().traverse(tracer));
        slot.clear = Some(|data, out| data.downcast_mut::<T>().unwrap().clear(out));
        slot
    }

    /// Get a reference to the data if the type matches.
    #[must_use]
    pub fn get<T: Any + 'static>(&self) -> Option<&T> {
        if self.type_id == TypeId::of::<T>() {
            self.data.downcast_ref()
        } else {
            None
        }
    }

    /// Get a mutable reference to the data if the type matches.
    pub fn get_mut<T: Any + 'static>(&mut self) -> Option<&mut T> {
        if self.type_id == TypeId::of::<T>() {
            self.data.downcast_mut()
        } else {
            None
        }
    }
}

// SAFETY: callbacks are installed together with the matching concrete type.
unsafe impl crate::object::Traverse for TypeDataSlot {
    fn traverse(&self, tracer: &mut crate::object::TraverseFn<'_>) {
        if let Some(traverse) = self.traverse {
            traverse(&*self.data, tracer);
        }
    }
    fn clear(&mut self, out: &mut Vec<PyObjectRef>) {
        if let Some(clear) = self.clear {
            clear(&mut *self.data, out);
        }
    }
}

/// Read guard for type data access, using mapped guard for zero-cost deref.
pub struct TypeDataRef<'a, T: 'static> {
    guard: PyMappedRwLockReadGuard<'a, T>,
}

impl<'a, T: Any + 'static> TypeDataRef<'a, T> {
    /// Try to create a TypeDataRef from a read guard.
    /// Returns None if the slot is empty or contains a different type.
    #[must_use]
    pub fn try_new(guard: PyRwLockReadGuard<'a, Option<TypeDataSlot>>) -> Option<Self> {
        PyRwLockReadGuard::try_map(guard, |opt| opt.as_ref().and_then(|slot| slot.get::<T>()))
            .ok()
            .map(|guard| Self { guard })
    }
}

impl<T: Any + 'static> core::ops::Deref for TypeDataRef<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

/// Write guard for type data access, using mapped guard for zero-cost deref.
pub struct TypeDataRefMut<'a, T: 'static> {
    guard: PyMappedRwLockWriteGuard<'a, T>,
}

impl<'a, T: Any + 'static> TypeDataRefMut<'a, T> {
    /// Try to create a TypeDataRefMut from a write guard.
    /// Returns None if the slot is empty or contains a different type.
    #[must_use]
    pub fn try_new(guard: PyRwLockWriteGuard<'a, Option<TypeDataSlot>>) -> Option<Self> {
        PyRwLockWriteGuard::try_map(guard, |opt| {
            opt.as_mut().and_then(|slot| slot.get_mut::<T>())
        })
        .ok()
        .map(|guard| Self { guard })
    }
}

impl<T: Any + 'static> core::ops::Deref for TypeDataRefMut<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl<T: Any + 'static> core::ops::DerefMut for TypeDataRefMut<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

#[macro_export]
macro_rules! atomic_func {
    ($x:expr) => {
        Some($x)
    };
}

// The corresponding field in CPython is `tp_` prefixed.
// e.g. name -> tp_name
#[derive(Default)]
#[non_exhaustive]
pub struct PyTypeSlots {
    /// # Safety
    /// For static types, always safe.
    /// For heap types, `__name__` must alive
    pub(crate) name: &'static str, // tp_name with <module>.<class> for print, not class name

    /// Full `tp_basicsize`: object header plus payload. `0` before type
    /// creation means "inherit the base size".
    pub basicsize: usize,
    pub itemsize: usize, // tp_itemsize

    // Methods to implement standard operations

    // Method suites for standard classes
    pub as_number: PyNumberSlots,
    pub as_sequence: PySequenceSlots,
    pub as_mapping: PyMappingSlots,

    // More standard operations (here for binary compatibility)
    pub hash: AtomicCell<Option<HashFunc>>,
    pub call: AtomicCell<Option<GenericMethod>>,
    /// Retained instance-call implementation, independent of automatic eligibility.
    pub vectorcall: AtomicCell<Option<VectorCallFunc>>,
    /// Nullable per-object lookup used by type's constructor dispatch.
    pub(crate) vectorcall_resolver: AtomicCell<Option<VectorcallResolver>>,
    /// Constructor implementation for this type object; never inherited.
    pub constructor_vectorcall: AtomicCell<Option<VectorCallFunc>>,
    pub str: AtomicCell<Option<StringifyFunc>>,
    pub repr: AtomicCell<Option<StringifyFunc>>,
    pub getattro: AtomicCell<Option<GetattroFunc>>,
    pub setattro: AtomicCell<Option<SetattroFunc>>,

    // Functions to access object as input/output buffer
    pub as_buffer: AtomicCell<Option<AsBufferFunc>>,
    /// bf_releasebuffer: releasing an export of this type is observable, so the
    /// type exposes `__release_buffer__`.
    pub has_release_buffer: AtomicCell<bool>,
    /// True when a Python-level `__release_buffer__` must be invoked on release.
    pub python_release_buffer: AtomicCell<bool>,

    // Assigned meaning in release 2.1
    // rich comparisons
    pub richcompare: AtomicCell<Option<RichCompareFunc>>,

    // Iterators
    pub iter: AtomicCell<Option<IterFunc>>,
    pub iternext: AtomicCell<Option<IterNextFunc>>,

    pub methods: &'static [PyMethodDef],

    // Flags to define presence of optional/expanded features.
    // One atomic word: runtime code sets and clears bits in place.
    pub flags: AtomicPyTypeFlags,

    // tp_doc
    pub doc: ItemDoc,

    // Strong reference on a heap type, borrowed reference on a static type
    // tp_base
    // tp_dict
    pub descr_get: AtomicCell<Option<DescrGetFunc>>,
    pub descr_set: AtomicCell<Option<DescrSetFunc>>,
    // tp_dictoffset
    pub init: AtomicCell<Option<InitFunc>>,
    // tp_alloc
    pub alloc: AtomicCell<Option<AllocFunc>>,
    pub new: AtomicCell<Option<NewFunc>>,
    /// The slots an extension supplied, shared with every type that inherited
    /// them. Reached through the trampolines held in the matching Rust slots,
    /// never read directly by the interpreter.
    pub(crate) c_slots: AtomicCell<Option<CSlotsPtr>>,
    /// C ABI entry points for the Rust slots this type defines.
    ///
    /// Written once, on the type that defines the slot. Subclasses do not copy
    /// it; the MRO walk in [`PyType::c_tp_new`] finds the definition.
    pub static_c_slots: AtomicCell<Option<&'static StaticCSlots>>,
    // tp_free
    // tp_is_gc
    // tp_bases
    // tp_mro
    // tp_cache
    // tp_subclasses
    // tp_weaklist
    pub del: AtomicCell<Option<DelFunc>>,

    /// Optional fast, VM-free predicate checked before `del` is invoked via
    /// `drop_slow_inner`/`try_call_finalizer`. Those call sites otherwise pay
    /// for attaching to a VM (`with_vm`) unconditionally whenever a type has
    /// a `del` slot at all, even when the type's own `del` is a documented
    /// no-op for the object's current state (e.g. an already-exhausted
    /// generator or coroutine). Returning `false` skips the `del` call
    /// entirely, avoiding that VM lookup; `None` (the default) preserves the
    /// prior behavior of always calling `del`.
    pub del_needed: AtomicCell<Option<DelNeededFunc>>,

    // The count of tp_members.
    pub member_count: usize,
}

impl PyTypeSlots {
    #[must_use]
    pub fn new(name: &'static str, flags: PyTypeFlags) -> Self {
        Self {
            name,
            flags: AtomicPyTypeFlags::from_plain(flags),
            ..Default::default()
        }
    }

    #[must_use]
    pub fn heap_default() -> Self {
        /*
        Self {
            init: AtomicCell::new(Some(init_wrapper)),
            ..Default::default()
        }
        */
        Self::default()
    }

    /// The C slots this type reaches, if any.
    #[must_use]
    pub fn c_slots(&self) -> Option<&CSlots> {
        // SAFETY: the pointer is set only from a table owned by a live heap
        // type, and a type that holds it keeps that owner alive through its
        // mro, so the target outlives this borrow.
        self.c_slots.load().map(|ptr| unsafe { &*ptr.as_ptr() })
    }

    /// What tp_new ultimately dispatches to, for the "is not safe" comparison.
    ///
    /// Every type whose tp_new came from C shares one trampoline, so comparing
    /// `new` alone cannot tell two of them apart. Opening the trampoline down
    /// to the C function it reads restores the distinction.
    #[must_use]
    pub fn new_identity(&self) -> Option<usize> {
        let new = self.new.load()?;
        if is_c_trampoline(new) {
            // A type carrying the trampoline without a table is malformed;
            // fall back to the trampoline itself rather than claiming no slot.
            return Some(
                self.c_slots()
                    .and_then(|c| c.new.load())
                    .map_or_else(|| fn_addr(new), fn_addr),
            );
        }
        Some(fn_addr(new))
    }
}

impl core::fmt::Debug for PyTypeSlots {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("PyTypeSlots")
    }
}

bitflagset::bitflagset! {
    #[derive(Copy, Clone, PartialEq, Eq)]
    pub struct PyTypeFlags(u64) {
        const INLINE_VALUES = 2;
        const MANAGED_WEAKREF = 3;
        const MANAGED_DICT = 4;
        const SEQUENCE = 5;
        const MAPPING = 6;
        const DISALLOW_INSTANTIATION = 7;
        const IMMUTABLETYPE = 8;
        const HEAPTYPE = 9;
        const BASETYPE = 10;
        const HAVE_VECTORCALL = 11;
        const HAVE_GC = 14;
        const METHOD_DESCRIPTOR = 17;
        const IS_ABSTRACT = 20;
        // Built-in types that match the subject itself in pattern matching
        // (bool, int, float, str, bytes, bytearray, list, tuple, dict, set, frozenset).
        // This is not a stable API.
        const _MATCH_SELF = 22;
        const LONG_SUBCLASS = 24;
        const LIST_SUBCLASS = 25;
        const TUPLE_SUBCLASS = 26;
        const BYTES_SUBCLASS = 27;
        const UNICODE_SUBCLASS = 28;
        const DICT_SUBCLASS = 29;
        const BASE_EXC_SUBCLASS = 30;
        const TYPE_SUBCLASS = 31;
        const HAS_DICT = 40;
        const HAS_WEAKREF = 41;
        #[cfg(debug_assertions)]
        const _CREATED_WITH_FLAGS = 63;
    }
}

bitflagset::atomic_bitflagset!(
    pub struct AtomicPyTypeFlags(core::sync::atomic::AtomicU64) on PyTypeFlags
);

impl PyTypeFlags {
    pub const HEAP_TYPE: Self = Self::from_slice(&[Self::HEAPTYPE, Self::BASETYPE]);

    pub const HEAP_TYPE_WITH_DICT: Self =
        Self::from_bits_retain(Self::HEAP_TYPE.bits() | (1u64 << (Self::HAS_DICT as u32)));

    pub const HEAP_TYPE_DICT_IMMUTABLE: Self = Self::from_bits_retain(
        Self::HEAP_TYPE_WITH_DICT.bits() | (1u64 << (Self::IMMUTABLETYPE as u32)),
    );

    pub const COLLECTION: Self = Self::from_slice(&[Self::SEQUENCE, Self::MAPPING]);

    pub const SUBCLASS_FLAGS: Self = Self::from_slice(&[
        Self::LONG_SUBCLASS,
        Self::LIST_SUBCLASS,
        Self::TUPLE_SUBCLASS,
        Self::BYTES_SUBCLASS,
        Self::UNICODE_SUBCLASS,
        Self::DICT_SUBCLASS,
        Self::BASE_EXC_SUBCLASS,
        Self::TYPE_SUBCLASS,
    ]);
}

impl AtomicPyTypeFlags {
    #[must_use]
    pub fn load(&self) -> PyTypeFlags {
        // Callers read `.bits()` (for example `PyType_GetFlags`), so bits
        // outside the named set must survive.
        PyTypeFlags::from_bits_retain(self.as_bits().load(core::sync::atomic::Ordering::Acquire))
    }

    #[must_use]
    pub fn has_feature(&self, flag: u8) -> bool {
        self.contains(&flag)
    }

    /// Replace `mask` bits with `value & mask`.
    pub fn replace_masked(&self, mask: PyTypeFlags, value: PyTypeFlags) {
        let mask_bits = mask.bits();
        let value_bits = (value & mask).bits();
        let _ = self.as_bits().try_update(
            core::sync::atomic::Ordering::AcqRel,
            core::sync::atomic::Ordering::Acquire,
            |old| Some((old & !mask_bits) | value_bits),
        );
    }

    /// Clear every bit set in `mask`.
    pub fn remove_masked(&self, mask: PyTypeFlags) {
        let _ = self
            .as_bits()
            .fetch_and(!mask.bits(), core::sync::atomic::Ordering::AcqRel);
    }
}

impl core::ops::BitOrAssign<PyTypeFlags> for AtomicPyTypeFlags {
    fn bitor_assign(&mut self, rhs: PyTypeFlags) {
        self.as_bits()
            .fetch_or(rhs.bits(), core::sync::atomic::Ordering::AcqRel);
    }
}

// `__flags__` is `PyMemberFlags::ATOMIC`, so the load reads this field as an `AtomicU64`.
// That relies on `AtomicPyTypeFlags` being `repr(transparent)` over `AtomicU64`.
const _: () = assert!(
    core::mem::size_of::<AtomicPyTypeFlags>()
        == core::mem::size_of::<core::sync::atomic::AtomicU64>()
        && core::mem::align_of::<AtomicPyTypeFlags>()
            == core::mem::align_of::<core::sync::atomic::AtomicU64>()
);

impl crate::builtins::descriptor::MemberLayout for AtomicPyTypeFlags {
    const KIND: crate::builtins::descriptor::MemberKind = {
        if core::mem::size_of::<core::ffi::c_ulong>() == 8 {
            crate::builtins::descriptor::MemberKind::ULong
        } else {
            crate::builtins::descriptor::MemberKind::ULongLong
        }
    };
    const ATOMIC: bool = true;
}

pub(crate) type GenericMethod = fn(&PyObject, FuncArgs, &VirtualMachine) -> PyResult;
/// Vectorcall function pointer (PEP 590).
/// args: owned positional args followed by kwarg values.
/// nargs: number of positional args (self prepended by caller if needed).
/// kwnames: keyword argument names (last kwnames.len() entries in args are kwarg values).
pub(crate) type VectorCallFunc = fn(
    &PyObject,              // callable
    Vec<PyObjectRef>,       // owned args (positional + kwarg values)
    usize,                  // nargs (positional count)
    Option<&[PyObjectRef]>, // kwnames (keyword argument names)
    &VirtualMachine,
) -> PyResult;
type VectorcallResolver = fn(&PyObject) -> Option<VectorCallFunc>;
pub(crate) type HashFunc = fn(&PyObject, &VirtualMachine) -> PyResult<PyHash>;
// CallFunc = GenericMethod
pub(crate) type StringifyFunc = fn(&PyObject, &VirtualMachine) -> PyResult<PyRef<PyStr>>;
pub(crate) type GetattroFunc = fn(&PyObject, &Py<PyStr>, &VirtualMachine) -> PyResult;
pub(crate) type SetattroFunc =
    fn(&PyObject, &Py<PyStr>, PySetterValue, &VirtualMachine) -> PyResult<()>;
/// bf_getbuffer
pub(crate) type AsBufferFunc = fn(&PyObject, BufferFlags, &VirtualMachine) -> PyResult<PyBuffer>;
pub(crate) type RichCompareFunc = fn(
    &PyObject,
    &PyObject,
    PyComparisonOp,
    &VirtualMachine,
) -> PyResult<Either<PyObjectRef, PyComparisonValue>>;
pub(crate) type IterFunc = fn(PyObjectRef, &VirtualMachine) -> PyResult;
pub(crate) type IterNextFunc = fn(&PyObject, &VirtualMachine) -> PyResult<PyIterReturn>;
pub(crate) type DescrGetFunc =
    fn(&PyObject, Option<&PyObject>, Option<&PyObject>, &VirtualMachine) -> PyResult;
pub(crate) type DescrSetFunc =
    fn(&PyObject, PyObjectRef, PySetterValue, &VirtualMachine) -> PyResult<()>;
pub(crate) type AllocFunc = fn(PyTypeRef, usize, &VirtualMachine) -> PyResult;
pub(crate) type NewFunc = fn(PyTypeRef, FuncArgs, &VirtualMachine) -> PyResult;
/// tp_new supplied by an extension module. It is never called through this
/// slot directly: `new` holds the trampoline that marshals the arguments and
/// reads this, so the two are stored and inherited together.
pub type CNewFunc = unsafe extern "C" fn(
    subtype: *mut Py<PyType>,
    args: *mut PyObject,
    kwds: *mut PyObject,
) -> *mut PyObject;
pub(crate) type InitFunc = fn(&PyObject, FuncArgs, &VirtualMachine) -> PyResult<()>;
pub(crate) type DelFunc = fn(&PyObject, &VirtualMachine) -> PyResult<()>;

// Sequence sub-slot function types
pub(crate) type SeqLenFunc = fn(PySequence<'_>, &VirtualMachine) -> PyResult<usize>;
pub(crate) type SeqConcatFunc = fn(PySequence<'_>, &PyObject, &VirtualMachine) -> PyResult;
pub(crate) type SeqRepeatFunc = fn(PySequence<'_>, isize, &VirtualMachine) -> PyResult;
pub(crate) type SeqItemFunc = fn(PySequence<'_>, isize, &VirtualMachine) -> PyResult;
pub(crate) type SeqAssItemFunc =
    fn(PySequence<'_>, isize, Option<PyObjectRef>, &VirtualMachine) -> PyResult<()>;
pub(crate) type SeqContainsFunc = fn(PySequence<'_>, &PyObject, &VirtualMachine) -> PyResult<bool>;

// Mapping sub-slot function types
pub(crate) type MapLenFunc = fn(PyMapping<'_>, &VirtualMachine) -> PyResult<usize>;
pub(crate) type MapSubscriptFunc = fn(PyMapping<'_>, &PyObject, &VirtualMachine) -> PyResult;
pub(crate) type MapAssSubscriptFunc =
    fn(PyMapping<'_>, &PyObject, Option<PyObjectRef>, &VirtualMachine) -> PyResult<()>;

// slot_bf_getbuffer
pub(crate) fn python_as_buffer(
    obj: &PyObject,
    flags: BufferFlags,
    vm: &VirtualMachine,
) -> PyResult<PyBuffer> {
    crate::builtins::memory::buffer_from_python_getbuffer(obj, flags, vm)
}

// slot_sq_length
pub(crate) fn len_wrapper(obj: &PyObject, vm: &VirtualMachine) -> PyResult<usize> {
    let ret = vm.call_special_method(obj, identifier!(vm, __len__), ())?;
    // `__len__` may return any object with `__index__`, not only `int`.
    let len = ret.try_index(vm)?;
    let len = len.as_bigint();
    if len.is_negative() {
        return Err(vm.new_value_error("__len__() should return >= 0"));
    }
    let len = len
        .to_isize()
        .ok_or_else(|| vm.new_overflow_error("cannot fit 'int' into an index-sized integer"))?;
    Ok(len as usize)
}

pub(crate) fn contains_wrapper(
    obj: &PyObject,
    needle: &PyObject,
    vm: &VirtualMachine,
) -> PyResult<bool> {
    let ret = vm.call_special_method(obj, identifier!(vm, __contains__), (needle,))?;
    ret.try_to_bool(vm)
}

macro_rules! number_unary_op_wrapper {
    ($name:ident) => {
        |a, vm| vm.call_special_method(a.deref(), identifier!(vm, $name), ())
    };
}
macro_rules! number_binary_op_wrapper {
    ($name:ident) => {
        |a, b, vm| vm.call_special_method(a, identifier!(vm, $name), (b.to_owned(),))
    };
}
// binary_op1 needs one function address across slot updates and deletions.
fn number_add_wrapper(a: &PyObject, b: &PyObject, vm: &VirtualMachine) -> PyResult {
    vm.call_special_method(a, identifier!(vm, __add__), (b.to_owned(),))
}
fn number_multiply_wrapper(a: &PyObject, b: &PyObject, vm: &VirtualMachine) -> PyResult {
    vm.call_special_method(a, identifier!(vm, __mul__), (b.to_owned(),))
}
fn number_right_multiply_wrapper(a: &PyObject, b: &PyObject, vm: &VirtualMachine) -> PyResult {
    vm.call_special_method(b, identifier!(vm, __rmul__), (a.to_owned(),))
}
fn number_inplace_add_wrapper(a: &PyObject, b: &PyObject, vm: &VirtualMachine) -> PyResult {
    vm.call_special_method(a, identifier!(vm, __iadd__), (b.to_owned(),))
}
fn number_inplace_multiply_wrapper(a: &PyObject, b: &PyObject, vm: &VirtualMachine) -> PyResult {
    vm.call_special_method(a, identifier!(vm, __imul__), (b.to_owned(),))
}

macro_rules! number_binary_right_op_wrapper {
    ($name:ident) => {
        |a, b, vm| vm.call_special_method(b, identifier!(vm, $name), (a.to_owned(),))
    };
}
macro_rules! number_ternary_op_wrapper {
    ($name:ident) => {
        |a, b, c, vm: &VirtualMachine| {
            if vm.is_none(c) {
                vm.call_special_method(a, identifier!(vm, $name), (b.to_owned(),))
            } else {
                // The modulus's slot is called with the original operands,
                // so the first one may not define the method at all.
                vm.call_special_method_opt(a, identifier!(vm, $name), (b.to_owned(), c.to_owned()))
                    .map(|ret| ret.unwrap_or_else(|| vm.ctx.not_implemented()))
            }
        }
    };
}
macro_rules! number_ternary_right_op_wrapper {
    ($name:ident) => {
        |a, b, c, vm: &VirtualMachine| {
            if vm.is_none(c) {
                vm.call_special_method(b, identifier!(vm, $name), (a.to_owned(),))
            } else {
                vm.call_special_method(b, identifier!(vm, $name), (a.to_owned(), c.to_owned()))
            }
        }
    };
}
fn getitem_wrapper<K: ToPyObject>(obj: &PyObject, needle: K, vm: &VirtualMachine) -> PyResult {
    vm.call_special_method(obj, identifier!(vm, __getitem__), (needle,))
}

fn setitem_wrapper<K: ToPyObject>(
    obj: &PyObject,
    needle: K,
    value: Option<PyObjectRef>,
    vm: &VirtualMachine,
) -> PyResult<()> {
    match value {
        Some(value) => vm.call_special_method(obj, identifier!(vm, __setitem__), (needle, value)),
        None => vm.call_special_method(obj, identifier!(vm, __delitem__), (needle,)),
    }
    .map(drop)
}

#[inline(never)]
fn mapping_setitem_wrapper(
    mapping: PyMapping<'_>,
    key: &PyObject,
    value: Option<PyObjectRef>,
    vm: &VirtualMachine,
) -> PyResult<()> {
    setitem_wrapper(mapping.obj, key, value, vm)
}

#[inline(never)]
fn mapping_getitem_wrapper(
    mapping: PyMapping<'_>,
    key: &PyObject,
    vm: &VirtualMachine,
) -> PyResult {
    getitem_wrapper(mapping.obj, key, vm)
}

#[inline(never)]
fn mapping_len_wrapper(mapping: PyMapping<'_>, vm: &VirtualMachine) -> PyResult<usize> {
    len_wrapper(mapping.obj, vm)
}

#[inline(never)]
fn sequence_len_wrapper(seq: PySequence<'_>, vm: &VirtualMachine) -> PyResult<usize> {
    len_wrapper(seq.obj, vm)
}

#[inline(never)]
fn sequence_getitem_wrapper(seq: PySequence<'_>, i: isize, vm: &VirtualMachine) -> PyResult {
    getitem_wrapper(seq.obj, i, vm)
}

#[inline(never)]
fn sequence_setitem_wrapper(
    seq: PySequence<'_>,
    i: isize,
    value: Option<PyObjectRef>,
    vm: &VirtualMachine,
) -> PyResult<()> {
    setitem_wrapper(seq.obj, i, value, vm)
}

#[inline(never)]
fn sequence_contains_wrapper(
    seq: PySequence<'_>,
    needle: &PyObject,
    vm: &VirtualMachine,
) -> PyResult<bool> {
    contains_wrapper(seq.obj, needle, vm)
}

fn repr_wrapper(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<PyRef<PyStr>> {
    let ret = vm.call_special_method(zelf, identifier!(vm, __repr__), ())?;
    match ret.downcast::<PyStr>() {
        Ok(value) => Ok(value),
        Err(obj) => Err(vm.new_type_error(wtf8_concat!(
            zelf.class().fully_qualified_name(vm)?,
            ".__repr__() must return a str, not ",
            obj.class().fully_qualified_name(vm)?
        ))),
    }
}

fn str_wrapper(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<PyRef<PyStr>> {
    let ret = vm.call_special_method(zelf, identifier!(vm, __str__), ())?;
    ret.downcast::<PyStr>().map_err(|obj| {
        vm.new_type_error(format!(
            "__str__ returned non-string (type {})",
            obj.class()
        ))
    })
}

fn hash_wrapper(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<PyHash> {
    let hash_obj = vm.call_special_method(zelf, identifier!(vm, __hash__), ())?;
    let py_int = hash_obj
        .downcast_ref::<PyInt>()
        .ok_or_else(|| vm.new_type_error("__hash__ method should return an integer"))?;
    let big_int = py_int.as_bigint();
    let hash = big_int
        .to_isize()
        .map_or_else(|| hash_bigint(big_int), fix_sentinel);
    Ok(hash)
}

/// Marks a type as unhashable. Similar to PyObject_HashNotImplemented in CPython
pub fn hash_not_implemented(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<PyHash> {
    Err(vm.new_type_error(format!("unhashable type: '{}'", zelf.class().slot_name())))
}

fn call_wrapper(zelf: &PyObject, args: FuncArgs, vm: &VirtualMachine) -> PyResult {
    // `__call__` can name the object being called, and dispatching it pushes no
    // Python frame, so nothing else counts the nesting.
    vm.with_recursion(" while calling a Python object", || {
        vm.call_special_method(zelf, identifier!(vm, __call__), args)
    })
}

// slot_tp_getattr_hook in CPython
fn getattro_wrapper(zelf: &PyObject, name: &Py<PyStr>, vm: &VirtualMachine) -> PyResult {
    let __getattribute__ = identifier!(vm, __getattribute__);
    let __getattr__ = identifier!(vm, __getattr__);
    let class = zelf.class();
    // Keep the original hook if attribute lookup replaces or removes it.
    let Some(getattr) = class.get_attr(__getattr__) else {
        return vm.call_special_method(zelf, __getattribute__, (name.to_owned(),));
    };
    let generic = class
        .get_attr(__getattribute__)
        .is_some_and(|getattribute| {
            vm.ctx
                .types
                .object_type
                .get_attr(__getattribute__)
                .is_some_and(|generic| getattribute.is(&generic))
        });
    // A generic miss does not need an AttributeError before calling the hook.
    let result = if generic {
        zelf.generic_getattr_opt(name, None, vm)
    } else {
        vm.call_special_method(zelf, __getattribute__, (name.to_owned(),))
            .map(Some)
    };
    match result {
        Ok(Some(value)) => return Ok(value),
        Ok(None) => {}
        Err(e) if e.fast_isinstance(vm.ctx.exceptions.attribute_error) => {}
        Err(e) => return Err(e),
    }
    // Bind only after lookup, using the instance's current class.
    if getattr
        .class()
        .slots
        .flags
        .has_feature(PyTypeFlags::METHOD_DESCRIPTOR)
    {
        getattr.call((zelf.to_owned(), name.to_owned()), vm)
    } else {
        let bound = vm.call_get_descriptor(&getattr, zelf).transpose()?;
        bound
            .as_ref()
            .unwrap_or(&getattr)
            .call((name.to_owned(),), vm)
    }
}

/// hackcheck: reject object.__setattr__/__delattr__ applied to a type
/// whose C-level tp_setattro is not the wrapped function.
pub(crate) fn hackcheck_setattro(
    obj: &PyObject,
    func: SetattroFunc,
    what: &str,
    vm: &VirtualMachine,
) -> PyResult<()> {
    let Some(_typ) = obj.downcast_ref::<PyType>() else {
        return Ok(());
    };
    let obj_cls = obj.class();
    let obj_setattro = obj_cls.slots.setattro.load();

    let mut defining = obj_cls.to_owned();
    {
        let mro = obj_cls.mro.read();
        for base in mro.iter().rev() {
            let base_setattro = base.slots.setattro.load();
            if is_slot_tp_setattro(base_setattro) {
                continue;
            } else if setattro_eq(base_setattro, obj_setattro) {
                defining = base.clone();
                break;
            }
        }
    }

    let mut base = Some(defining);
    while let Some(b) = base {
        let b_setattro = b.slots.setattro.load();
        if setattro_eq(b_setattro, Some(func)) {
            return Ok(());
        } else if !is_slot_tp_setattro(b_setattro) {
            return Err(vm.new_type_error(format!(
                "can't apply this {what} to {} object",
                obj_cls.slot_name()
            )));
        }
        base = b.base.load_owned();
    }
    Ok(())
}

fn is_slot_tp_setattro(f: Option<SetattroFunc>) -> bool {
    f.is_some_and(|f| fn_addr(f) == fn_addr(setattro_wrapper as SetattroFunc))
}

fn setattro_eq(a: Option<SetattroFunc>, b: Option<SetattroFunc>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => fn_addr(a) == fn_addr(b),
        (None, None) => true,
        _ => false,
    }
}

fn setattro_wrapper(
    zelf: &PyObject,
    name: &Py<PyStr>,
    value: PySetterValue,
    vm: &VirtualMachine,
) -> PyResult<()> {
    let name = name.to_owned();
    match value {
        PySetterValue::Assign(value) => {
            vm.call_special_method(zelf, identifier!(vm, __setattr__), (name, value))?;
        }
        PySetterValue::Delete => {
            vm.call_special_method(zelf, identifier!(vm, __delattr__), (name,))?;
        }
    };
    Ok(())
}

pub(crate) fn richcompare_wrapper(
    zelf: &PyObject,
    other: &PyObject,
    op: PyComparisonOp,
    vm: &VirtualMachine,
) -> PyResult<Either<PyObjectRef, PyComparisonValue>> {
    // slot_tp_richcompare / _PyObject_MaybeCallSpecialOneArg: a missing
    // method, or a data descriptor whose __get__ raises AttributeError,
    // is NotImplemented rather than an error.
    match vm.get_special_method(zelf, op.method_name(&vm.ctx))? {
        Some(meth) => meth.invoke((other.to_owned(),), vm).map(Either::A),
        None => Ok(Either::B(PyComparisonValue::NotImplemented)),
    }
}

fn iter_wrapper(zelf: PyObjectRef, vm: &VirtualMachine) -> PyResult {
    // slot_tp_iter: if __iter__ is None, the type is explicitly not iterable
    let cls = zelf.class();
    let iter_attr = cls.get_attr(identifier!(vm, __iter__));
    match iter_attr {
        Some(attr) if vm.is_none(&attr) => {
            Err(vm.new_type_error(format!("'{}' object is not iterable", cls.slot_name())))
        }
        _ => vm.call_special_method(&zelf, identifier!(vm, __iter__), ()),
    }
}

fn bool_wrapper(num: PyNumber<'_>, vm: &VirtualMachine) -> PyResult<bool> {
    let result = vm.call_special_method(num.obj, identifier!(vm, __bool__), ())?;
    // __bool__ must return exactly bool, not int subclass
    if !result.class().is(vm.ctx.types.bool_type) {
        return Err(vm.new_type_error(format!(
            "__bool__ should return bool, returned {}",
            result.class().name()
        )));
    }
    Ok(crate::builtins::bool_::get_value(&result))
}

/// PyObject_SelfIter in CPython
#[expect(clippy::unnecessary_wraps, reason = "Needs to comply with a signature")]
const fn self_iter(zelf: PyObjectRef, _vm: &VirtualMachine) -> PyResult {
    Ok(zelf)
}

fn iternext_wrapper(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<PyIterReturn> {
    PyIterReturn::from_pyresult(
        vm.call_special_method(zelf, identifier!(vm, __next__), ()),
        vm,
    )
}

fn descr_get_wrapper(
    zelf: &PyObject,
    obj: Option<&PyObject>,
    cls: Option<&PyObject>,
    vm: &VirtualMachine,
) -> PyResult {
    // slot_tp_descr_get calls the raw type attribute with all three arguments.
    // Binding it first would omit self for builtin functions and incorrectly
    // invoke the descriptor protocol of static/class/custom __get__ objects.
    // Keep both the callable and self owned across user code that deletes them.
    vm.with_recursion(" while calling a Python object", || {
        let Some(get) = zelf.class().get_attr(identifier!(vm, __get__)) else {
            return Ok(zelf.to_owned());
        };
        get.call(
            (
                zelf.to_owned(),
                obj.map(PyObject::to_owned),
                cls.map(PyObject::to_owned),
            ),
            vm,
        )
    })
}

fn descr_set_wrapper(
    zelf: &PyObject,
    obj: PyObjectRef,
    value: PySetterValue,
    vm: &VirtualMachine,
) -> PyResult<()> {
    match value {
        PySetterValue::Assign(val) => {
            vm.call_special_method(zelf, identifier!(vm, __set__), (obj, val))
        }
        PySetterValue::Delete => vm.call_special_method(zelf, identifier!(vm, __delete__), (obj,)),
    }
    .map(drop)
}

fn init_wrapper(obj: &PyObject, args: FuncArgs, vm: &VirtualMachine) -> PyResult<()> {
    let res = vm.call_special_method(obj, identifier!(vm, __init__), args)?;
    if !vm.is_none(&res) {
        return Err(vm.new_type_error(format!(
            "__init__() should return None, not '{:.200}'",
            res.class().name()
        )));
    }
    Ok(())
}

pub(crate) fn new_wrapper(cls: PyTypeRef, mut args: FuncArgs, vm: &VirtualMachine) -> PyResult {
    let new = cls.as_object().get_attr(identifier!(vm, __new__), vm)?;
    args.prepend_arg(cls.into());
    new.call(args, vm)
}

fn del_wrapper(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<()> {
    vm.call_special_method(zelf, identifier!(vm, __del__), ())?;
    Ok(())
}

/// Result of looking up a slot function in MRO.
enum SlotLookupResult<T> {
    /// Found a native slot function from a wrapper_descriptor.
    NativeSlot(T),
    /// Found a Python-level method (not a native slot).
    /// The caller should use the wrapper function.
    PythonMethod,
    /// No method with this name found in MRO at all.
    /// The caller should inherit the slot from MRO.
    NotFound,
}

impl PyType {
    /// Update slots based on dunder method changes
    ///
    /// Iterates SLOT_DEFS to find all slots matching the given name and updates them.
    /// Also recursively updates subclasses that don't have their own definition.
    pub(crate) fn update_slot<const ADD: bool>(
        &self,
        name: &'static PyStrInterned,
        vm: &VirtualMachine,
    ) {
        debug_assert!(name.as_str().starts_with("__"));
        debug_assert!(name.as_str().ends_with("__"));

        // Find all slot_defs matching this name and update each
        // NOTE: Collect into Vec first to avoid issues during iteration
        let defs: Vec<_> = find_slot_defs_by_name(name.as_str()).collect();
        for def in defs {
            self.update_one_slot::<ADD>(def.accessor, name, vm);
        }

        // Recursively update subclasses that don't have their own definition
        self.update_subclasses::<ADD>(name, vm);
    }

    /// Recursively update subclasses' slots
    /// recurse_down_subclasses
    fn update_subclasses<const ADD: bool>(
        &self,
        name: &'static PyStrInterned,
        vm: &VirtualMachine,
    ) {
        let children = self.with_subclass_list(Self::collect_subclass_types);
        for subclass in children {
            // Skip if subclass has its own definition for this attribute
            if subclass.namespace(vm).contains(name) {
                continue;
            }

            // Update subclass's slots
            for def in find_slot_defs_by_name(name.as_str()) {
                subclass.update_one_slot::<ADD>(def.accessor, name, vm);
            }

            // Recurse into subclass's subclasses
            subclass.update_subclasses::<ADD>(name, vm);
        }
    }

    /// Update a single slot
    fn update_one_slot<const ADD: bool>(
        &self,
        accessor: SlotAccessor,
        name: &'static PyStrInterned,
        vm: &VirtualMachine,
    ) {
        let ctx = &vm.ctx;
        use crate::builtins::descriptor::{PyWrapper, SlotFunc};

        // Helper macro for main slots
        macro_rules! update_main_slot {
            ($slot:ident, $wrapper:expr, $variant:ident) => {{
                if ADD {
                    match self.lookup_slot_in_mro(name, vm, |sf| {
                        if let SlotFunc::$variant(f) = sf {
                            Some(*f)
                        } else {
                            None
                        }
                    }) {
                        SlotLookupResult::NativeSlot(func) => {
                            self.slots.$slot.store(Some(func));
                        }
                        SlotLookupResult::PythonMethod => {
                            self.slots.$slot.store(Some($wrapper));
                        }
                        SlotLookupResult::NotFound => {
                            accessor.inherit_from_mro(self);
                        }
                    }
                } else {
                    accessor.inherit_from_mro(self);
                }
            }};
        }

        // Helper macro for number/sequence/mapping sub-slots
        macro_rules! update_sub_slot {
            ($group:ident, $slot:ident, $wrapper:expr, $variant:ident) => {{
                // Fall back to the value inherited for this exact field. Left and
                // right binary ops (e.g. add / right_add) share one accessor but
                // occupy distinct fields, so the fallback must target this field
                // rather than the accessor's default field, otherwise resolving
                // an absent right op would overwrite the left op's dispatcher.
                let inherit_this_field = || {
                    let mro = self.mro.read();
                    let inherited = mro[1..]
                        .iter()
                        .find_map(|cls| cls.slots.$group.$slot.load());
                    self.slots.$group.$slot.store(inherited);
                };
                if ADD {
                    // Check if this type defines any method that maps to this slot.
                    // Some slots like SqAssItem/MpAssSubscript are shared by multiple
                    // methods (__setitem__ and __delitem__). If any of those methods
                    // is defined, we must use the wrapper to ensure Python method calls.
                    let has_own = {
                        // Check the current method name
                        let mut result = self.namespace(vm).contains(name);
                        // For ass_item/ass_subscript slots, also check the paired method
                        // (__setitem__ and __delitem__ share the same slot)
                        if !result
                            && (stringify!($slot) == "ass_item"
                                || stringify!($slot) == "ass_subscript")
                        {
                            let setitem = ctx.intern_str("__setitem__");
                            let delitem = ctx.intern_str("__delitem__");
                            result = self.namespace(vm).contains(setitem)
                                || self.namespace(vm).contains(delitem);
                        }
                        result
                    };
                    // Reify the wrapper at a single site so the own and inherited
                    // branches store the same fn item. binary_op1 compares slot
                    // fn addresses to decide whether a subclass overrides the op;
                    // duplicating the wrapper closure across branches yields
                    // distinct addresses in unmerged debug builds and breaks that
                    // comparison for an inherited slot.
                    let store_wrapper = || self.slots.$group.$slot.store(Some($wrapper));
                    if has_own {
                        store_wrapper();
                    } else {
                        match self.lookup_slot_in_mro(name, vm, |sf| {
                            if let SlotFunc::$variant(f) = sf {
                                Some(*f)
                            } else {
                                None
                            }
                        }) {
                            SlotLookupResult::NativeSlot(func) => {
                                self.slots.$group.$slot.store(Some(func));
                            }
                            SlotLookupResult::PythonMethod => {
                                store_wrapper();
                            }
                            SlotLookupResult::NotFound => {
                                inherit_this_field();
                            }
                        }
                    }
                } else {
                    inherit_this_field();
                }
            }};
        }

        macro_rules! native_sequence_wrapper {
            ($name:ident, $slot:pat) => {
                self.get_attr(identifier!(ctx, $name)).is_some_and(|attr| {
                    attr.class().is(ctx.types.wrapper_descriptor_type)
                        && attr.downcast_ref::<PyWrapper>().is_some_and(|descr| {
                            descr.name.as_str() == stringify!($name)
                                && self.mro.read().iter().any(|cls| cls.is(descr.typ))
                                && matches!(descr.wrapped, $slot)
                        })
                })
            };
        }

        match accessor {
            // === Main slots ===
            SlotAccessor::TpRepr => update_main_slot!(repr, repr_wrapper, Repr),
            SlotAccessor::TpStr => update_main_slot!(str, str_wrapper, Str),
            SlotAccessor::TpHash => {
                // Special handling for __hash__ = None
                if ADD {
                    let method = self.namespace(vm).get(name).or_else(|| {
                        self.mro
                            .read()
                            .iter()
                            .find_map(|cls| cls.namespace(vm).get(name))
                    });

                    if method.as_ref().is_some_and(|m| m.is(&ctx.none)) {
                        self.slots.hash.store(Some(hash_not_implemented));
                    } else {
                        match self.lookup_slot_in_mro(name, vm, |sf| {
                            if let SlotFunc::Hash(f) = sf {
                                Some(*f)
                            } else {
                                None
                            }
                        }) {
                            SlotLookupResult::NativeSlot(func) => {
                                self.slots.hash.store(Some(func));
                            }
                            SlotLookupResult::PythonMethod => {
                                self.slots.hash.store(Some(hash_wrapper));
                            }
                            SlotLookupResult::NotFound => {
                                accessor.inherit_from_mro(self);
                            }
                        }
                    }
                } else {
                    accessor.inherit_from_mro(self);
                }
            }
            SlotAccessor::TpCall => {
                update_main_slot!(call, call_wrapper, Call);
                // Generic __call__ disables automatic dispatch, not retained raw support.
                // A missing call slot alone does not revoke the CPython eligibility flag.
                if self.slots.call.load().map(fn_addr)
                    == Some(fn_addr(call_wrapper as GenericMethod))
                {
                    self.slots.flags.remove(PyTypeFlags::HAVE_VECTORCALL);
                }
            }
            SlotAccessor::TpIter => update_main_slot!(iter, iter_wrapper, Iter),
            SlotAccessor::TpIternext => update_main_slot!(iternext, iternext_wrapper, IterNext),
            SlotAccessor::TpInit => update_main_slot!(init, init_wrapper, Init),
            SlotAccessor::TpNew => {
                // A type that owns a C tp_new keeps its trampoline: its
                // `__new__` entry is the wrapper over that slot, not a
                // definition replacing it. A type that merely inherited the
                // slot is not exempt, since `__new__` can be defined over it.
                let own = self.slots.c_slots.load();
                let owns_table = own.is_some()
                    && own != self.base.deref().and_then(|base| base.slots.c_slots.load());
                if owns_table {
                    return;
                }

                // __new__ is a staticmethod, not a PyWrapper descriptor, so
                // lookup_slot_in_mro cannot classify it. Resolve __new__
                // through the MRO dicts instead: a Python-level definition
                // needs the dynamic new_wrapper, while a native type's
                // builtin __new__ entry (or no entry at all) means the slot
                // is inherited from the solid base, matching update_one_slot's
                // tp_new special case over the tp_base-inherited value.
                let needs_wrapper = if ADD && self.namespace(vm).contains(name) {
                    true
                } else {
                    // mro[0] is self, so skip it
                    self.mro.read()[1..]
                        .iter()
                        .find(|cls| cls.namespace(vm).contains(name))
                        .is_some_and(|cls| {
                            cls.slots.new.load().map(|f| fn_addr(f))
                                == Some(fn_addr(new_wrapper as NewFunc))
                        })
                };
                if needs_wrapper {
                    // A Python-level __new__ replaces the C slot outright, so
                    // the table goes with the trampoline it was reached by.
                    self.slots.new.store(Some(new_wrapper));
                    self.slots.c_slots.store(None);
                    self.slots.vectorcall.store(None);
                } else {
                    let base = self.base.deref();
                    self.slots
                        .new
                        .store(base.and_then(|base| base.slots.new.load()));
                    self.slots
                        .c_slots
                        .store(base.and_then(|base| base.slots.c_slots.load()));
                }
            }
            SlotAccessor::TpDel => update_main_slot!(del, del_wrapper, Del),
            SlotAccessor::TpGetattro => {
                // __getattribute__ and __getattr__ share the same slot, so both
                // names must be resolved together: a Python-level definition of
                // either one forces the dispatching wrapper, and the native
                // slot is only usable when every resolved name agrees on it.
                // __getattr__ has no native wrapper, so finding it anywhere in
                // the MRO always selects the wrapper.
                // This resolution reads the current attribute dicts, so it
                // applies the same whether a name was just added or removed.
                let extract = |sf: &SlotFunc| match sf {
                    SlotFunc::GetAttro(f) => Some(*f),
                    _ => None,
                };
                let getattribute =
                    self.lookup_slot_in_mro(identifier!(ctx, __getattribute__), vm, extract);
                let getattr = self.lookup_slot_in_mro(identifier!(ctx, __getattr__), vm, extract);
                use SlotLookupResult::{NativeSlot, NotFound, PythonMethod};
                match (getattribute, getattr) {
                    (PythonMethod, _) | (_, PythonMethod) => {
                        self.slots.getattro.store(Some(getattro_wrapper));
                    }
                    (NativeSlot(getattribute), NativeSlot(getattr)) => {
                        let func = if fn_addr(getattribute) == fn_addr(getattr) {
                            getattribute
                        } else {
                            getattro_wrapper
                        };
                        self.slots.getattro.store(Some(func));
                    }
                    (NativeSlot(func), NotFound) | (NotFound, NativeSlot(func)) => {
                        self.slots.getattro.store(Some(func));
                    }
                    (NotFound, NotFound) => {
                        accessor.inherit_from_mro(self);
                    }
                }
            }
            SlotAccessor::TpSetattro => {
                // __setattr__ and __delattr__ share the same slot, so both
                // names must be resolved together: a Python-level override of
                // either one forces the dispatching wrapper, and the native
                // slot is only usable when every resolved name agrees on it.
                // This resolution reads the current attribute dicts, so it
                // applies the same whether a name was just added or removed.
                let extract = |sf: &SlotFunc| match sf {
                    SlotFunc::SetAttro(f) | SlotFunc::DelAttro(f) => Some(*f),
                    _ => None,
                };
                let setattr = self.lookup_slot_in_mro(identifier!(ctx, __setattr__), vm, extract);
                let delattr = self.lookup_slot_in_mro(identifier!(ctx, __delattr__), vm, extract);
                use SlotLookupResult::{NativeSlot, NotFound, PythonMethod};
                match (setattr, delattr) {
                    (PythonMethod, _) | (_, PythonMethod) => {
                        self.slots.setattro.store(Some(setattro_wrapper));
                    }
                    (NativeSlot(set), NativeSlot(del)) => {
                        let func = if fn_addr(set) == fn_addr(del) {
                            set
                        } else {
                            setattro_wrapper
                        };
                        self.slots.setattro.store(Some(func));
                    }
                    (NativeSlot(func), NotFound) | (NotFound, NativeSlot(func)) => {
                        self.slots.setattro.store(Some(func));
                    }
                    (NotFound, NotFound) => {
                        accessor.inherit_from_mro(self);
                    }
                }
            }
            SlotAccessor::TpDescrGet => update_main_slot!(descr_get, descr_get_wrapper, DescrGet),
            SlotAccessor::TpDescrSet => {
                // __set__ and __delete__ share the same slot, so both names
                // must be resolved together: a Python-level definition of
                // either one forces the dispatching wrapper, and the native
                // slot is only usable when every resolved name agrees on it.
                // This resolution reads the current attribute dicts, so it
                // applies the same whether a name was just added or removed.
                let extract = |sf: &SlotFunc| match sf {
                    SlotFunc::DescrSet(f) | SlotFunc::DescrDel(f) => Some(*f),
                    _ => None,
                };
                let set = self.lookup_slot_in_mro(identifier!(ctx, __set__), vm, extract);
                let delete = self.lookup_slot_in_mro(identifier!(ctx, __delete__), vm, extract);
                use SlotLookupResult::{NativeSlot, NotFound, PythonMethod};
                match (set, delete) {
                    (PythonMethod, _) | (_, PythonMethod) => {
                        self.slots.descr_set.store(Some(descr_set_wrapper));
                    }
                    (NativeSlot(set), NativeSlot(delete)) => {
                        let func = if fn_addr(set) == fn_addr(delete) {
                            set
                        } else {
                            descr_set_wrapper
                        };
                        self.slots.descr_set.store(Some(func));
                    }
                    (NativeSlot(func), NotFound) | (NotFound, NativeSlot(func)) => {
                        self.slots.descr_set.store(Some(func));
                    }
                    (NotFound, NotFound) => {
                        accessor.inherit_from_mro(self);
                    }
                }
            }

            // === Rich compare (__lt__, __le__, __eq__, __ne__, __gt__, __ge__) ===
            SlotAccessor::TpRichcompare => {
                if ADD {
                    // Check if self or any class in MRO has a Python-defined comparison method
                    // All comparison ops share the same slot, so if any is overridden anywhere
                    // in the hierarchy with a Python function, we need to use the wrapper
                    let cmp_names = [
                        identifier!(ctx, __eq__),
                        identifier!(ctx, __ne__),
                        identifier!(ctx, __lt__),
                        identifier!(ctx, __le__),
                        identifier!(ctx, __gt__),
                        identifier!(ctx, __ge__),
                    ];

                    let has_python_cmp = {
                        // Check self first, then the rest of the MRO
                        cmp_names.iter().any(|n| self.namespace(vm).contains(n))
                            || self.mro.read()[1..].iter().any(|cls| {
                                cmp_names.iter().any(|n| {
                                    cls.namespace(vm).get(n).is_some_and(|attr| {
                                        // Check if it's a Python function (not a native descriptor)
                                        !attr.class().is(ctx.types.wrapper_descriptor_type)
                                            && !attr.class().is(ctx.types.method_descriptor_type)
                                            && !attr
                                                .class()
                                                .is(ctx.types.classmethod_descriptor_type)
                                    })
                                })
                            })
                    };

                    if has_python_cmp {
                        // Use wrapper to call the Python method
                        self.slots.richcompare.store(Some(richcompare_wrapper));
                    } else {
                        match self.lookup_slot_in_mro(name, vm, |sf| {
                            if let SlotFunc::RichCompare(f, _) = sf {
                                Some(*f)
                            } else {
                                None
                            }
                        }) {
                            SlotLookupResult::NativeSlot(func) => {
                                self.slots.richcompare.store(Some(func));
                            }
                            SlotLookupResult::PythonMethod => {
                                self.slots.richcompare.store(Some(richcompare_wrapper));
                            }
                            SlotLookupResult::NotFound => {
                                accessor.inherit_from_mro(self);
                            }
                        }
                    }
                } else {
                    accessor.inherit_from_mro(self);
                }
            }

            // === Number binary operations ===
            SlotAccessor::NbAdd => {
                if name.as_str() == "__radd__" {
                    update_sub_slot!(
                        as_number,
                        right_add,
                        number_binary_right_op_wrapper!(__radd__),
                        NumBinary
                    )
                }
                let native_concat = self
                    .get_attr(identifier!(ctx, __add__))
                    .is_some_and(|attr| {
                        attr.class().is(ctx.types.wrapper_descriptor_type)
                            && attr.downcast_ref::<PyWrapper>().is_some_and(|descr| {
                                descr.name.as_str() == "__add__"
                                    && self.mro.read().iter().any(|cls| cls.is(descr.typ))
                                    && matches!(descr.wrapped, SlotFunc::SeqConcat(_))
                            })
                    });
                if native_concat {
                    // Native sequence addition stays in sq_concat unless nb_add
                    // already participates or __radd__ needs its shared dispatcher.
                    // Like CPython's resolve_slotdups, preserve an existing numeric
                    // wrapper when an override is replaced or deleted.
                    let needs_numeric = self.slots.as_number.add.load().is_some()
                        || self.slots.as_sequence.concat.load().is_none()
                        || self.get_attr(identifier!(ctx, __radd__)).is_some();
                    self.slots
                        .as_number
                        .add
                        .store(needs_numeric.then_some(number_add_wrapper));
                } else if name.as_str() == "__add__" {
                    update_sub_slot!(as_number, add, number_add_wrapper, NumBinary)
                }
            }
            SlotAccessor::NbInplaceAdd => {
                if native_sequence_wrapper!(__iadd__, SlotFunc::SeqConcat(_)) {
                    // Unlike repeat wrappers, both inplace-add slots accept an
                    // object argument. Keep the numeric dispatcher ahead of
                    // reflected addition, including after deleting an override.
                    self.slots
                        .as_number
                        .inplace_add
                        .store(Some(number_inplace_add_wrapper));
                } else {
                    update_sub_slot!(
                        as_number,
                        inplace_add,
                        number_inplace_add_wrapper,
                        NumBinary
                    )
                }
            }
            SlotAccessor::NbSubtract => {
                if name.as_str() == "__rsub__" {
                    update_sub_slot!(
                        as_number,
                        right_subtract,
                        number_binary_right_op_wrapper!(__rsub__),
                        NumBinary
                    )
                } else {
                    update_sub_slot!(
                        as_number,
                        subtract,
                        number_binary_op_wrapper!(__sub__),
                        NumBinary
                    )
                }
            }
            SlotAccessor::NbInplaceSubtract => {
                update_sub_slot!(
                    as_number,
                    inplace_subtract,
                    number_binary_op_wrapper!(__isub__),
                    NumBinary
                )
            }
            SlotAccessor::NbMultiply => {
                let native_left = native_sequence_wrapper!(__mul__, SlotFunc::SeqRepeat(_));
                let native_right = native_sequence_wrapper!(__rmul__, SlotFunc::SeqRepeat(_));
                // CPython has a single numeric multiply slot for both names.
                // Keep native repeat in sq_repeat unless either name needs the
                // numeric dispatcher, or that dispatcher was already installed.
                let needs_numeric = self.slots.as_number.multiply.load().is_some()
                    || self.slots.as_number.right_multiply.load().is_some()
                    || self.slots.as_sequence.repeat.load().is_none()
                    || (!native_left && self.get_attr(identifier!(ctx, __mul__)).is_some())
                    || (!native_right && self.get_attr(identifier!(ctx, __rmul__)).is_some());
                if native_right {
                    self.slots
                        .as_number
                        .right_multiply
                        .store(needs_numeric.then_some(number_right_multiply_wrapper));
                } else if name.as_str() == "__rmul__" {
                    update_sub_slot!(
                        as_number,
                        right_multiply,
                        number_right_multiply_wrapper,
                        NumBinary
                    )
                }
                if native_left {
                    self.slots
                        .as_number
                        .multiply
                        .store(needs_numeric.then_some(number_multiply_wrapper));
                } else if name.as_str() == "__mul__" {
                    update_sub_slot!(as_number, multiply, number_multiply_wrapper, NumBinary)
                }
            }
            SlotAccessor::NbInplaceMultiply => {
                if native_sequence_wrapper!(__imul__, SlotFunc::SeqRepeat(_)) {
                    let needs_numeric = self.slots.as_number.inplace_multiply.load().is_some()
                        || self.slots.as_sequence.inplace_repeat.load().is_none();
                    self.slots
                        .as_number
                        .inplace_multiply
                        .store(needs_numeric.then_some(number_inplace_multiply_wrapper));
                } else {
                    update_sub_slot!(
                        as_number,
                        inplace_multiply,
                        number_inplace_multiply_wrapper,
                        NumBinary
                    )
                }
            }
            SlotAccessor::NbRemainder => {
                if name.as_str() == "__rmod__" {
                    update_sub_slot!(
                        as_number,
                        right_remainder,
                        number_binary_right_op_wrapper!(__rmod__),
                        NumBinary
                    )
                } else {
                    update_sub_slot!(
                        as_number,
                        remainder,
                        number_binary_op_wrapper!(__mod__),
                        NumBinary
                    )
                }
            }
            SlotAccessor::NbInplaceRemainder => {
                update_sub_slot!(
                    as_number,
                    inplace_remainder,
                    number_binary_op_wrapper!(__imod__),
                    NumBinary
                )
            }
            SlotAccessor::NbDivmod => {
                if name.as_str() == "__rdivmod__" {
                    update_sub_slot!(
                        as_number,
                        right_divmod,
                        number_binary_right_op_wrapper!(__rdivmod__),
                        NumBinary
                    )
                } else {
                    update_sub_slot!(
                        as_number,
                        divmod,
                        number_binary_op_wrapper!(__divmod__),
                        NumBinary
                    )
                }
            }
            SlotAccessor::NbPower => {
                if name.as_str() == "__rpow__" {
                    update_sub_slot!(
                        as_number,
                        right_power,
                        number_ternary_right_op_wrapper!(__rpow__),
                        NumTernary
                    )
                } else {
                    update_sub_slot!(
                        as_number,
                        power,
                        number_ternary_op_wrapper!(__pow__),
                        NumTernary
                    )
                }
            }
            SlotAccessor::NbInplacePower => {
                update_sub_slot!(
                    as_number,
                    inplace_power,
                    number_ternary_op_wrapper!(__ipow__),
                    NumTernary
                )
            }
            SlotAccessor::NbFloorDivide => {
                if name.as_str() == "__rfloordiv__" {
                    update_sub_slot!(
                        as_number,
                        right_floor_divide,
                        number_binary_right_op_wrapper!(__rfloordiv__),
                        NumBinary
                    )
                } else {
                    update_sub_slot!(
                        as_number,
                        floor_divide,
                        number_binary_op_wrapper!(__floordiv__),
                        NumBinary
                    )
                }
            }
            SlotAccessor::NbInplaceFloorDivide => {
                update_sub_slot!(
                    as_number,
                    inplace_floor_divide,
                    number_binary_op_wrapper!(__ifloordiv__),
                    NumBinary
                )
            }
            SlotAccessor::NbTrueDivide => {
                if name.as_str() == "__rtruediv__" {
                    update_sub_slot!(
                        as_number,
                        right_true_divide,
                        number_binary_right_op_wrapper!(__rtruediv__),
                        NumBinary
                    )
                } else {
                    update_sub_slot!(
                        as_number,
                        true_divide,
                        number_binary_op_wrapper!(__truediv__),
                        NumBinary
                    )
                }
            }
            SlotAccessor::NbInplaceTrueDivide => {
                update_sub_slot!(
                    as_number,
                    inplace_true_divide,
                    number_binary_op_wrapper!(__itruediv__),
                    NumBinary
                )
            }
            SlotAccessor::NbMatrixMultiply => {
                if name.as_str() == "__rmatmul__" {
                    update_sub_slot!(
                        as_number,
                        right_matrix_multiply,
                        number_binary_right_op_wrapper!(__rmatmul__),
                        NumBinary
                    )
                } else {
                    update_sub_slot!(
                        as_number,
                        matrix_multiply,
                        number_binary_op_wrapper!(__matmul__),
                        NumBinary
                    )
                }
            }
            SlotAccessor::NbInplaceMatrixMultiply => {
                update_sub_slot!(
                    as_number,
                    inplace_matrix_multiply,
                    number_binary_op_wrapper!(__imatmul__),
                    NumBinary
                )
            }

            // === Number bitwise operations ===
            SlotAccessor::NbLshift => {
                if name.as_str() == "__rlshift__" {
                    update_sub_slot!(
                        as_number,
                        right_lshift,
                        number_binary_right_op_wrapper!(__rlshift__),
                        NumBinary
                    )
                } else {
                    update_sub_slot!(
                        as_number,
                        lshift,
                        number_binary_op_wrapper!(__lshift__),
                        NumBinary
                    )
                }
            }
            SlotAccessor::NbInplaceLshift => {
                update_sub_slot!(
                    as_number,
                    inplace_lshift,
                    number_binary_op_wrapper!(__ilshift__),
                    NumBinary
                )
            }
            SlotAccessor::NbRshift => {
                if name.as_str() == "__rrshift__" {
                    update_sub_slot!(
                        as_number,
                        right_rshift,
                        number_binary_right_op_wrapper!(__rrshift__),
                        NumBinary
                    )
                } else {
                    update_sub_slot!(
                        as_number,
                        rshift,
                        number_binary_op_wrapper!(__rshift__),
                        NumBinary
                    )
                }
            }
            SlotAccessor::NbInplaceRshift => {
                update_sub_slot!(
                    as_number,
                    inplace_rshift,
                    number_binary_op_wrapper!(__irshift__),
                    NumBinary
                )
            }
            SlotAccessor::NbAnd => {
                if name.as_str() == "__rand__" {
                    update_sub_slot!(
                        as_number,
                        right_and,
                        number_binary_right_op_wrapper!(__rand__),
                        NumBinary
                    )
                } else {
                    update_sub_slot!(
                        as_number,
                        and,
                        number_binary_op_wrapper!(__and__),
                        NumBinary
                    )
                }
            }
            SlotAccessor::NbInplaceAnd => {
                update_sub_slot!(
                    as_number,
                    inplace_and,
                    number_binary_op_wrapper!(__iand__),
                    NumBinary
                )
            }
            SlotAccessor::NbXor => {
                if name.as_str() == "__rxor__" {
                    update_sub_slot!(
                        as_number,
                        right_xor,
                        number_binary_right_op_wrapper!(__rxor__),
                        NumBinary
                    )
                } else {
                    update_sub_slot!(
                        as_number,
                        xor,
                        number_binary_op_wrapper!(__xor__),
                        NumBinary
                    )
                }
            }
            SlotAccessor::NbInplaceXor => {
                update_sub_slot!(
                    as_number,
                    inplace_xor,
                    number_binary_op_wrapper!(__ixor__),
                    NumBinary
                )
            }
            SlotAccessor::NbOr => {
                if name.as_str() == "__ror__" {
                    update_sub_slot!(
                        as_number,
                        right_or,
                        number_binary_right_op_wrapper!(__ror__),
                        NumBinary
                    )
                } else {
                    update_sub_slot!(as_number, or, number_binary_op_wrapper!(__or__), NumBinary)
                }
            }
            SlotAccessor::NbInplaceOr => {
                update_sub_slot!(
                    as_number,
                    inplace_or,
                    number_binary_op_wrapper!(__ior__),
                    NumBinary
                )
            }

            // === Number unary operations ===
            SlotAccessor::NbNegative => {
                update_sub_slot!(
                    as_number,
                    negative,
                    number_unary_op_wrapper!(__neg__),
                    NumUnary
                )
            }
            SlotAccessor::NbPositive => {
                update_sub_slot!(
                    as_number,
                    positive,
                    number_unary_op_wrapper!(__pos__),
                    NumUnary
                )
            }
            SlotAccessor::NbAbsolute => {
                update_sub_slot!(
                    as_number,
                    absolute,
                    number_unary_op_wrapper!(__abs__),
                    NumUnary
                )
            }
            SlotAccessor::NbInvert => {
                update_sub_slot!(
                    as_number,
                    invert,
                    number_unary_op_wrapper!(__invert__),
                    NumUnary
                )
            }
            SlotAccessor::NbBool => {
                update_sub_slot!(as_number, boolean, bool_wrapper, NumBoolean)
            }
            SlotAccessor::NbInt => {
                update_sub_slot!(as_number, int, number_unary_op_wrapper!(__int__), NumUnary)
            }
            SlotAccessor::NbFloat => {
                update_sub_slot!(
                    as_number,
                    float,
                    number_unary_op_wrapper!(__float__),
                    NumUnary
                )
            }
            SlotAccessor::NbIndex => {
                update_sub_slot!(
                    as_number,
                    index,
                    number_unary_op_wrapper!(__index__),
                    NumUnary
                )
            }

            // === Sequence slots ===
            SlotAccessor::SqLength => {
                update_sub_slot!(as_sequence, length, sequence_len_wrapper, SeqLength)
            }
            SlotAccessor::SqConcat => {
                // Python __add__ overrides use nb_add, not the inherited sq_concat.
                let concat = match self.lookup_slot_in_mro(name, vm, |sf| {
                    if let SlotFunc::SeqConcat(f) = sf {
                        Some(*f)
                    } else {
                        None
                    }
                }) {
                    SlotLookupResult::NativeSlot(func) => Some(func),
                    SlotLookupResult::PythonMethod | SlotLookupResult::NotFound => None,
                };
                self.slots.as_sequence.concat.store(concat);
            }
            SlotAccessor::SqInplaceConcat => {
                // Python __iadd__ overrides use nb_inplace_add, not the
                // inherited sq_inplace_concat.
                let inplace_concat = match self.lookup_slot_in_mro(name, vm, |sf| {
                    if let SlotFunc::SeqConcat(f) = sf {
                        Some(*f)
                    } else {
                        None
                    }
                }) {
                    SlotLookupResult::NativeSlot(func) => Some(func),
                    SlotLookupResult::PythonMethod | SlotLookupResult::NotFound => None,
                };
                self.slots.as_sequence.inplace_concat.store(inplace_concat);
            }
            SlotAccessor::SqRepeat | SlotAccessor::SqInplaceRepeat => {
                // Python `__mul__`/`__rmul__`/`__imul__` overrides use the number slots and
                // leave no sequence repeat, as with `sq_concat`.
                let (names, field) = if matches!(accessor, SlotAccessor::SqRepeat) {
                    (
                        &[identifier!(ctx, __mul__), identifier!(ctx, __rmul__)][..],
                        &self.slots.as_sequence.repeat,
                    )
                } else {
                    (
                        &[identifier!(ctx, __imul__)][..],
                        &self.slots.as_sequence.inplace_repeat,
                    )
                };
                let mut repeat = None;
                for &name in names {
                    match self.lookup_slot_in_mro(name, vm, |sf| {
                        if let SlotFunc::SeqRepeat(f) = sf {
                            Some(*f)
                        } else {
                            None
                        }
                    }) {
                        SlotLookupResult::NativeSlot(func) => repeat = repeat.or(Some(func)),
                        SlotLookupResult::PythonMethod => {
                            repeat = None;
                            break;
                        }
                        SlotLookupResult::NotFound => {}
                    }
                }
                field.store(repeat);
            }
            SlotAccessor::SqItem => {
                update_sub_slot!(as_sequence, item, sequence_getitem_wrapper, SeqItem)
            }
            SlotAccessor::SqAssItem => {
                // SqAssItem is shared by __setitem__ (SeqSetItem) and __delitem__ (SeqDelItem)
                if ADD {
                    let has_own = {
                        let setitem = ctx.intern_str("__setitem__");
                        let delitem = ctx.intern_str("__delitem__");
                        self.namespace(vm).contains(setitem) || self.namespace(vm).contains(delitem)
                    };
                    if has_own {
                        self.slots
                            .as_sequence
                            .ass_item
                            .store(Some(sequence_setitem_wrapper));
                    } else {
                        match self.lookup_slot_in_mro(name, vm, |sf| match sf {
                            SlotFunc::SeqSetItem(f) | SlotFunc::SeqDelItem(f) => Some(*f),
                            _ => None,
                        }) {
                            SlotLookupResult::NativeSlot(func) => {
                                self.slots.as_sequence.ass_item.store(Some(func));
                            }
                            SlotLookupResult::PythonMethod => {
                                self.slots
                                    .as_sequence
                                    .ass_item
                                    .store(Some(sequence_setitem_wrapper));
                            }
                            SlotLookupResult::NotFound => {
                                accessor.inherit_from_mro(self);
                            }
                        }
                    }
                } else {
                    accessor.inherit_from_mro(self);
                }
            }
            SlotAccessor::SqContains => {
                update_sub_slot!(
                    as_sequence,
                    contains,
                    sequence_contains_wrapper,
                    SeqContains
                )
            }

            // === Mapping slots ===
            SlotAccessor::MpLength => {
                update_sub_slot!(as_mapping, length, mapping_len_wrapper, MapLength)
            }
            SlotAccessor::MpSubscript => {
                update_sub_slot!(as_mapping, subscript, mapping_getitem_wrapper, MapSubscript)
            }
            SlotAccessor::MpAssSubscript => {
                // MpAssSubscript is shared by __setitem__ (MapSetSubscript) and __delitem__ (MapDelSubscript)
                if ADD {
                    let has_own = {
                        let setitem = ctx.intern_str("__setitem__");
                        let delitem = ctx.intern_str("__delitem__");
                        self.namespace(vm).contains(setitem) || self.namespace(vm).contains(delitem)
                    };
                    if has_own {
                        self.slots
                            .as_mapping
                            .ass_subscript
                            .store(Some(mapping_setitem_wrapper));
                    } else {
                        match self.lookup_slot_in_mro(name, vm, |sf| match sf {
                            SlotFunc::MapSetSubscript(f) | SlotFunc::MapDelSubscript(f) => Some(*f),
                            _ => None,
                        }) {
                            SlotLookupResult::NativeSlot(func) => {
                                self.slots.as_mapping.ass_subscript.store(Some(func));
                            }
                            SlotLookupResult::PythonMethod => {
                                self.slots
                                    .as_mapping
                                    .ass_subscript
                                    .store(Some(mapping_setitem_wrapper));
                            }
                            SlotLookupResult::NotFound => {
                                accessor.inherit_from_mro(self);
                            }
                        }
                    }
                } else {
                    accessor.inherit_from_mro(self);
                }
            }

            // === Buffer protocol ===
            SlotAccessor::BfGetBuffer => {
                if ADD {
                    match self.lookup_slot_in_mro(name, vm, |sf| {
                        if let SlotFunc::GetBuffer(f) = sf {
                            Some(*f)
                        } else {
                            None
                        }
                    }) {
                        SlotLookupResult::NativeSlot(func) => {
                            self.slots.as_buffer.store(Some(func));
                        }
                        SlotLookupResult::PythonMethod => {
                            self.slots.as_buffer.store(Some(python_as_buffer));
                        }
                        SlotLookupResult::NotFound => {
                            accessor.inherit_from_mro(self);
                        }
                    }
                } else {
                    accessor.inherit_from_mro(self);
                }
            }
            SlotAccessor::BfReleaseBuffer => {
                // Which of the two implementations `__release_buffer__` resolves to
                // decides whether buffer release has to call back into Python.
                if ADD {
                    match self.lookup_slot_in_mro(name, vm, |sf| {
                        if matches!(sf, SlotFunc::ReleaseBuffer) {
                            Some(())
                        } else {
                            None
                        }
                    }) {
                        SlotLookupResult::NativeSlot(()) => {
                            self.slots.python_release_buffer.store(false);
                            self.slots.has_release_buffer.store(true);
                        }
                        SlotLookupResult::PythonMethod => {
                            self.slots.python_release_buffer.store(true);
                            self.slots.has_release_buffer.store(true);
                        }
                        SlotLookupResult::NotFound => {
                            accessor.inherit_from_mro(self);
                        }
                    }
                } else {
                    accessor.inherit_from_mro(self);
                }
            }

            // Reserved slots - no-op
            _ => {}
        }
    }

    /// Look up a method in MRO and extract the slot function if it's a slot wrapper.
    fn lookup_slot_in_mro<T: Copy>(
        &self,
        name: &'static PyStrInterned,
        vm: &VirtualMachine,
        extract: impl Fn(&crate::builtins::descriptor::SlotFunc) -> Option<T>,
    ) -> SlotLookupResult<T> {
        let ctx = &vm.ctx;
        use crate::builtins::descriptor::PyWrapper;

        // Helper to check if a class is a subclass of another by checking MRO
        let is_subclass_of = |subclass_mro: &[PyRef<Self>], superclass: &Py<Self>| -> bool {
            subclass_mro.iter().any(|c| c.is(superclass))
        };

        // Helper to extract slot from an attribute if it's a wrapper descriptor
        // and the wrapper's type is compatible with the given class.
        // bpo-37619: wrapper descriptor from wrong class should not be used directly.
        let try_extract = |attr: &PyObject, for_class_mro: &[PyRef<Self>]| -> Option<T> {
            if attr.class().is(ctx.types.wrapper_descriptor_type) {
                attr.downcast_ref::<PyWrapper>().and_then(|wrapper| {
                    // Only extract slot if for_class is a subclass of wrapper.typ
                    if is_subclass_of(for_class_mro, wrapper.typ) {
                        extract(&wrapper.wrapped)
                    } else {
                        None
                    }
                })
            } else {
                None
            }
        };

        let mro = self.mro.read();

        // Look up in self's dict first
        let attr_name = self.namespace(vm).get(name);
        if let Some(attr) = attr_name {
            if let Some(func) = try_extract(&attr, &mro) {
                return SlotLookupResult::NativeSlot(func);
            }
            return SlotLookupResult::PythonMethod;
        }

        // Look up in MRO (mro[0] is self, so skip it)
        for (i, cls) in mro[1..].iter().enumerate() {
            let attr_name = cls.namespace(vm).get(name);
            if let Some(attr) = attr_name {
                // Use the slice starting from this class in MRO
                if let Some(func) = try_extract(&attr, &mro[i + 1..]) {
                    return SlotLookupResult::NativeSlot(func);
                }
                return SlotLookupResult::PythonMethod;
            }
        }
        // No method found in MRO
        SlotLookupResult::NotFound
    }
}

/// Trait for types that can be constructed via Python's `__new__` method.
///
/// `slot_new` corresponds to the `__new__` type slot.
///
/// In most cases, `__new__` simply initializes the payload and assigns a type,
/// so you only need to override `py_new`. The default `slot_new` implementation
/// will call `py_new` and then wrap the result with `into_ref_with_type`.
///
/// However, if a subtype requires more than just payload initialization
/// (e.g., returning an existing object for optimization, setting attributes
/// after creation, or special handling of the class type), you should override
/// `slot_new` directly instead of `py_new`.
///
/// # When to use `py_new` only (most common case):
/// - Simple payload initialization that just creates `Self`
/// - The type doesn't need special handling for subtypes
///
/// # When to override `slot_new`:
/// - Returning existing objects (e.g., `PyInt`, `PyStr`, `PyBool` for optimization)
/// - Setting attributes or dict entries after object creation
/// - Special class type handling (e.g., `PyType` and its metaclasses)
/// - Post-creation mutations that require `PyRef`
#[pyclass]
pub trait Constructor: PyPayload + core::fmt::Debug {
    type Args: FromArgs;

    /// When true, extra keywords are dropped if a subclass replaced `tp_init`.
    const DROP_KWARGS_WHEN_INIT_OVERRIDDEN: bool = false;

    /// The type slot for `__new__`. Override this only when you need special
    /// behavior beyond simple payload creation.
    #[inline]
    #[pyslot]
    fn slot_new(cls: PyTypeRef, args: FuncArgs, vm: &VirtualMachine) -> PyResult {
        // The name is the type the slot was written for, not the subclass being
        // constructed, so a subclass reports what its base declares.
        let args = if Self::DROP_KWARGS_WHEN_INIT_OVERRIDDEN {
            drop_kwargs_if_init_overridden(&cls, Self::class(&vm.ctx), args)
        } else {
            args
        };
        let args: Self::Args = args.bind_for(vm, Callee::of::<Self>(vm))?;
        let payload = Self::py_new(&cls, args, vm)?;
        // Exception reduction distinguishes an absent dictionary from an
        // allocated empty one, including exceptions with specialized payloads.
        let instance = if cls.slots.flags.has_feature(PyTypeFlags::BASE_EXC_SUBCLASS) {
            payload.into_ref_with_type_lazy_dict(vm, cls)
        } else {
            payload.into_ref_with_type(vm, cls)
        };
        instance.map(Into::into)
    }

    /// Creates the payload for this type. In most cases, just implement this method
    /// and let the default `slot_new` handle wrapping with the correct type.
    fn py_new(cls: &Py<PyType>, args: Self::Args, vm: &VirtualMachine) -> PyResult<Self>;
}

/// Extra keywords are ignored when a subclass has replaced `tp_init`.
pub(crate) fn drop_kwargs_if_init_overridden(
    cls: &Py<PyType>,
    base: &Py<PyType>,
    mut args: FuncArgs,
) -> FuncArgs {
    if args.kwargs.is_empty() {
        return args;
    }
    let uses_base_init = cls.slots.init.load().map(fn_addr) == base.slots.init.load().map(fn_addr);
    if !(cls.is(base) || uses_base_init) {
        args.kwargs = Default::default();
    }
    args
}

pub trait DefaultConstructor: PyPayload + Default + core::fmt::Debug {}

impl<T> Constructor for T
where
    T: DefaultConstructor,
{
    type Args = FuncArgs;

    fn slot_new(cls: PyTypeRef, _args: FuncArgs, vm: &VirtualMachine) -> PyResult {
        Self::default().into_ref_with_type(vm, cls).map(Into::into)
    }

    fn py_new(cls: &Py<PyType>, _args: Self::Args, vm: &VirtualMachine) -> PyResult<Self> {
        Err(vm.new_type_error(format!("cannot create {} instances", cls.slot_name())))
    }
}

/// Legacy adapter for the Python `__init__` slot.
///
/// This trait does nothing any more. Remove `Initializer` from `with(...)`.
/// For typed arguments, define
/// `#[pymethod] fn __init__(zelf: &Py<Self>, args: Args, vm: &VirtualMachine) -> PyResult<()>`
/// in the class's `#[pyclass]` impl. For raw `FuncArgs`, define
/// `#[pyslot] fn slot_init(zelf: &PyObject, args: FuncArgs, vm: &VirtualMachine) -> PyResult<()>`.
///
/// ```ignore
/// #[pyclass]
/// impl MyType {
///     #[pymethod]
///     fn __init__(zelf: &Py<Self>, args: MyArgs, vm: &VirtualMachine) -> PyResult<()> {
///         todo!()
///     }
/// }
/// ```
///
/// ```ignore
/// #[pyclass]
/// impl MyType {
///     #[pyslot]
///     fn slot_init(zelf: &PyObject, args: FuncArgs, vm: &VirtualMachine) -> PyResult<()> {
///         let zelf: &Py<Self> = zelf.try_to_ref(vm)?;
///         todo!()
///     }
/// }
/// ```
#[deprecated(
    note = "Define #[pymethod] fn __init__(zelf: &Py<Self>, args: Args, vm: &VirtualMachine) -> PyResult<()> for typed arguments, or #[pyslot] fn slot_init(zelf: &PyObject, args: FuncArgs, vm: &VirtualMachine) -> PyResult<()> for raw FuncArgs"
)]
pub trait Initializer {}

// Used by the typed #[pymethod] slot wrapper.
// Extra keywords are ignored when DROP_KWARGS_WHEN_NEW_OVERRIDDEN is set and a
// subclass replaced tp_new. Removed kwargs stay alive until init returns.
#[doc(hidden)]
#[inline]
pub fn invoke_typed_initializer<
    T: PyPayload,
    A: FromArgs,
    const DROP_KWARGS_WHEN_NEW_OVERRIDDEN: bool,
>(
    zelf: &PyObject,
    args: FuncArgs,
    vm: &VirtualMachine,
    init: impl FnOnce(&Py<T>, A, &VirtualMachine) -> PyResult<()>,
) -> PyResult<()> {
    let zelf = match zelf.try_to_ref::<T>(vm) {
        Ok(zelf) => zelf,
        Err(err) => {
            debug_assert!(
                !zelf.fast_isinstance(T::class(&vm.ctx)),
                "This type `{}` doesn't seem to support `init`. Override `slot_init` instead",
                zelf.class().name()
            );
            return Err(err);
        }
    };
    let (args, _dropped_kwargs) = if DROP_KWARGS_WHEN_NEW_OVERRIDDEN && !args.kwargs.is_empty() {
        let cls = zelf.class();
        let base = T::class(&vm.ctx);
        if !cls.is(base) && cls.slots.new.load().map(fn_addr) != base.slots.new.load().map(fn_addr)
        {
            let mut args = args;
            let dropped_kwargs = core::mem::take(&mut args.kwargs);
            (args, Some(dropped_kwargs))
        } else {
            (args, None)
        }
    } else {
        (args, None)
    };
    let args: A = args.bind_for(vm, Callee::of::<T>(vm))?;
    init(zelf, args, vm)
}

/// Legacy adapter for the Python __del__ slot. Define the special method
/// directly instead; this trait is no longer used to register slots.
#[deprecated(
    note = "Define #[pymethod] fn __del__(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<()> or #[pyslot] fn slot_del(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<()> instead"
)]
pub trait Destructor {}

/// Used by the typed #[pymethod] destructor slot wrapper.
#[doc(hidden)]
#[inline]
pub fn invoke_typed_destructor<T: PyPayload>(
    zelf: &PyObject,
    vm: &VirtualMachine,
    del: impl FnOnce(&Py<T>, &VirtualMachine) -> PyResult<()>,
) -> PyResult<()> {
    let zelf = zelf
        .downcast_ref()
        .ok_or_else(|| vm.new_type_error("unexpected payload for __del__"))?;
    del(zelf, vm)
}

#[pyclass]
pub trait Callable: PyPayload {
    type Args: FromArgs;

    #[inline]
    #[pyslot]
    fn slot_call(zelf: &PyObject, args: FuncArgs, vm: &VirtualMachine) -> PyResult {
        let zelf = zelf.downcast_ref().ok_or_else(|| {
            let repr = zelf.repr(vm);
            let help: Wtf8Buf = if let Ok(repr) = repr.as_ref() {
                repr.as_wtf8().to_owned()
            } else {
                zelf.class().name().to_owned().into()
            };
            let mut msg = Wtf8Buf::from("unexpected payload for __call__ of ");
            msg.push_wtf8(&help);
            vm.new_type_error(msg)
        })?;
        let args = args.bind_for(vm, Callee::of::<Self>(vm))?;
        Self::call(zelf, args, vm)
    }

    fn call(zelf: &Py<Self>, args: Self::Args, vm: &VirtualMachine) -> PyResult;
}

#[pyclass]
pub trait GetDescriptor: PyPayload {
    #[pyslot]
    fn descr_get(
        zelf: &PyObject,
        obj: Option<&PyObject>,
        cls: Option<&PyObject>,
        vm: &VirtualMachine,
    ) -> PyResult;

    #[inline]
    fn _as_pyref<'a>(zelf: &'a PyObject, vm: &VirtualMachine) -> PyResult<&'a Py<Self>> {
        zelf.try_to_value(vm)
    }

    #[inline]
    fn _unwrap<'a, 'b>(
        zelf: &'a PyObject,
        obj: Option<&'b PyObject>,
        vm: &'b VirtualMachine,
    ) -> PyResult<(&'a Py<Self>, &'b PyObject)> {
        let zelf = Self::_as_pyref(zelf, vm)?;
        let obj = obj.unwrap_or_else(|| vm.ctx.none.as_object());
        Ok((zelf, obj))
    }

    #[inline]
    fn _cls_is(cls: &Option<&PyObject>, other: &impl Borrow<PyObject>) -> bool {
        cls.is_some_and(|cls| other.borrow().is(cls))
    }
}

/// Legacy adapter for a native `__hash__` slot.
///
/// Define a fixed-signature `#[pymethod]` named `__hash__` instead.
/// For Python-level dispatch from Rust, call `obj.hash(vm)`.
#[pyclass]
#[deprecated(
    note = "Define a fixed-signature #[pymethod] fn __hash__ returning PyResult<PyHash> instead"
)]
pub trait Hashable: PyPayload {
    #[inline]
    #[pyslot]
    fn slot_hash(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<PyHash> {
        let zelf = zelf
            .downcast_ref()
            .ok_or_else(|| vm.new_type_error("unexpected payload for __hash__"))?;
        Self::hash(zelf, vm)
    }

    fn hash(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<PyHash>;
}

/// Legacy adapter for the Python `__repr__` slot.
///
/// Remove `Representable` from `#[pyclass(with(...))]` and define
/// `#[pymethod] fn __repr__(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<PyStrRef>`
/// in the class's `#[pyclass]` implementation instead. Downcast `zelf` to the
/// concrete payload there and return a Python string directly. If the existing
/// implementation returns a `String` or `Wtf8Buf`, construct the result with
/// `vm.ctx.new_str`; propagate any exception with `?`.
///
/// For example, given a payload `MyType` with an existing `format_repr`
/// helper that returns `PyResult<String>`:
///
/// ```ignore
/// #[pyclass]
/// impl MyType {
///     #[pymethod]
///     fn __repr__(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<PyStrRef> {
///         let zelf = zelf
///             .downcast_ref::<Self>()
///             .ok_or_else(|| vm.new_type_error("unexpected payload for __repr__"))?;
///         Ok(vm.ctx.new_str(zelf.format_repr(vm)?))
///     }
/// }
/// ```
///
/// For Rust callers that want Python-level dispatch, call `obj.repr(vm)`.
#[pyclass]
#[deprecated(
    note = "Define a fixed-signature #[pymethod] fn __repr__ returning PyResult<PyStrRef> instead"
)]
pub trait Representable: PyPayload {
    #[inline]
    #[pyslot]
    fn slot_repr(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<PyRef<PyStr>> {
        let zelf = zelf
            .downcast_ref()
            .ok_or_else(|| vm.new_type_error("unexpected payload for __repr__"))?;
        Self::repr(zelf, vm)
    }

    #[inline]
    fn repr(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<PyRef<PyStr>> {
        let repr = Self::repr_wtf8(zelf, vm)?;
        Ok(vm.ctx.new_str(repr))
    }

    fn repr_wtf8(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<Wtf8Buf> {
        Self::repr_str(zelf, vm).map(|utf8| utf8.into())
    }
    fn repr_str(_zelf: &Py<Self>, _vm: &VirtualMachine) -> PyResult<String> {
        unreachable!("Representable requires overriding either repr_str or repr_wtf8")
    }
}

#[pyclass]
pub trait Comparable: PyPayload {
    #[inline]
    #[pyslot]
    fn slot_richcompare(
        zelf: &PyObject,
        other: &PyObject,
        op: PyComparisonOp,
        vm: &VirtualMachine,
    ) -> PyResult<Either<PyObjectRef, PyComparisonValue>> {
        let zelf = zelf.downcast_ref().ok_or_else(|| {
            vm.new_type_error(format!(
                "unexpected payload for {}",
                op.method_name(&vm.ctx).as_str()
            ))
        })?;
        Self::cmp(zelf, other, op, vm).map(Either::B)
    }

    fn cmp(
        zelf: &Py<Self>,
        other: &PyObject,
        op: PyComparisonOp,
        vm: &VirtualMachine,
    ) -> PyResult<PyComparisonValue>;
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
#[repr(transparent)]
pub struct PyComparisonOp(ComparisonOperator);

impl From<ComparisonOperator> for PyComparisonOp {
    fn from(op: ComparisonOperator) -> Self {
        Self(op)
    }
}

#[allow(non_upper_case_globals)]
impl PyComparisonOp {
    pub const Lt: Self = Self(ComparisonOperator::Less);
    pub const Gt: Self = Self(ComparisonOperator::Greater);
    pub const Ne: Self = Self(ComparisonOperator::NotEqual);
    pub const Eq: Self = Self(ComparisonOperator::Equal);
    pub const Le: Self = Self(ComparisonOperator::LessOrEqual);
    pub const Ge: Self = Self(ComparisonOperator::GreaterOrEqual);
}

impl PyComparisonOp {
    pub fn eq_only(
        self,
        f: impl FnOnce() -> PyResult<PyComparisonValue>,
    ) -> PyResult<PyComparisonValue> {
        match self {
            Self::Eq => f(),
            Self::Ne => f().map(|x| x.map(|eq| !eq)),
            _ => Ok(PyComparisonValue::NotImplemented),
        }
    }

    #[must_use]
    pub fn eval_ord(self, ord: Ordering) -> bool {
        match self {
            Self::Lt => ord == Ordering::Less,
            Self::Le => ord != Ordering::Greater,
            Self::Eq => ord == Ordering::Equal,
            Self::Ne => ord != Ordering::Equal,
            Self::Gt => ord == Ordering::Greater,
            Self::Ge => ord != Ordering::Less,
        }
    }

    #[must_use]
    pub const fn swapped(self) -> Self {
        match self {
            Self::Lt => Self::Gt,
            Self::Le => Self::Ge,
            Self::Eq => Self::Eq,
            Self::Ne => Self::Ne,
            Self::Ge => Self::Le,
            Self::Gt => Self::Lt,
        }
    }

    pub fn method_name(self, ctx: &Context) -> &'static PyStrInterned {
        match self {
            Self::Lt => identifier!(ctx, __lt__),
            Self::Le => identifier!(ctx, __le__),
            Self::Eq => identifier!(ctx, __eq__),
            Self::Ne => identifier!(ctx, __ne__),
            Self::Ge => identifier!(ctx, __ge__),
            Self::Gt => identifier!(ctx, __gt__),
        }
    }

    #[must_use]
    pub const fn operator_token(self) -> &'static str {
        match self {
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Eq => "==",
            Self::Ne => "!=",
            Self::Ge => ">=",
            Self::Gt => ">",
        }
    }

    /// Returns an appropriate return value for the comparison when a and b are the same object, if an
    /// appropriate return value exists.
    #[inline]
    pub fn identical_optimization(
        self,
        a: &impl Borrow<PyObject>,
        b: &impl Borrow<PyObject>,
    ) -> Option<bool> {
        self.map_eq(|| a.borrow().is(b.borrow()))
    }

    /// The answer to this comparison for two operands that `equal` reports as
    /// equal or not, or `None` for an ordering operator, which equality alone
    /// cannot settle -- `equal` is not called in that case.
    ///
    /// This is what lets a type answer `==` and `!=` with an equality test
    /// rather than with an ordering: the two agree on the answer, but equality
    /// can settle a length mismatch without looking at the contents at all.
    ///
    /// The two neighbouring helpers answer different questions: [`Self::map_eq`]
    /// answers only where its predicate holds, so a caller still handles the
    /// other side, and [`Self::eq_only`] declares the comparison
    /// `NotImplemented` for an ordering operator. This one leaves the ordering
    /// operators to the caller, which is what a type with a real ordering
    /// needs.
    #[inline]
    pub fn eval_eq(self, equal: impl FnOnce() -> bool) -> Option<bool> {
        match self {
            Self::Eq => Some(equal()),
            Self::Ne => Some(!equal()),
            _ => None,
        }
    }

    /// Returns `Some(true)` when self is `Eq` and `f()` returns true. Returns `Some(false)` when self
    /// is `Ne` and `f()` returns true. Otherwise returns `None`.
    #[inline]
    pub fn map_eq(self, f: impl FnOnce() -> bool) -> Option<bool> {
        let eq = match self {
            Self::Eq => true,
            Self::Ne => false,
            _ => return None,
        };
        f().then_some(eq)
    }
}

#[pyclass]
pub trait GetAttr: PyPayload {
    #[pyslot]
    fn slot_getattro(obj: &PyObject, name: &Py<PyStr>, vm: &VirtualMachine) -> PyResult {
        let zelf = obj
            .downcast_ref()
            .ok_or_else(|| vm.new_type_error("unexpected payload for __getattribute__"))?;
        Self::getattro(zelf, name, vm)
    }

    fn getattro(zelf: &Py<Self>, name: &Py<PyStr>, vm: &VirtualMachine) -> PyResult;
}

#[pyclass]
pub trait SetAttr: PyPayload {
    #[pyslot]
    #[inline]
    fn slot_setattro(
        obj: &PyObject,
        name: &Py<PyStr>,
        value: PySetterValue,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        let zelf = obj
            .downcast_ref::<Self>()
            .ok_or_else(|| vm.new_type_error("unexpected payload for __setattr__"))?;
        Self::setattro(zelf, name, value, vm)
    }

    fn setattro(
        zelf: &Py<Self>,
        name: &Py<PyStr>,
        value: PySetterValue,
        vm: &VirtualMachine,
    ) -> PyResult<()>;
}

#[pyclass]
pub trait AsBuffer: PyPayload {
    /// bf_releasebuffer: set when releasing an export of this type is observable,
    /// i.e. the exporter counts exports. Such types expose `__release_buffer__`.
    const RELEASE_BUFFER: bool = false;

    #[inline]
    #[pyslot]
    fn slot_as_buffer(
        zelf: &PyObject,
        flags: BufferFlags,
        vm: &VirtualMachine,
    ) -> PyResult<PyBuffer> {
        let zelf = zelf
            .downcast_ref()
            .ok_or_else(|| vm.new_type_error("unexpected payload for as_buffer"))?;
        let buffer = Self::as_buffer(zelf, vm)?;
        if let Err(exc) = flags.check_writable(buffer.desc.readonly, "Object is not writable.", vm)
        {
            // An acquisition that cannot be served never happened, so the
            // exporter's release is undone without running the Python hook.
            buffer.abort_acquisition();
            return Err(exc);
        }
        Ok(buffer)
    }

    fn as_buffer(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<PyBuffer>;
}

#[pyclass]
pub trait AsMapping: PyPayload {
    fn as_mapping() -> &'static PyMappingMethods;

    #[inline]
    #[must_use]
    fn mapping_downcast(mapping: PyMapping<'_>) -> &Py<Self> {
        unsafe { mapping.obj.downcast_unchecked_ref() }
    }

    fn extend_slots(slots: &mut PyTypeSlots) {
        slots.as_mapping.copy_from(Self::as_mapping());
    }
}

#[pyclass]
pub trait AsSequence: PyPayload {
    fn as_sequence() -> &'static PySequenceMethods;

    #[inline]
    #[must_use]
    fn sequence_downcast(seq: PySequence<'_>) -> &Py<Self> {
        unsafe { seq.obj.downcast_unchecked_ref() }
    }

    fn extend_slots(slots: &mut PyTypeSlots) {
        slots.as_sequence.copy_from(Self::as_sequence());
    }
}

#[pyclass]
pub trait AsNumber: PyPayload {
    #[pyslot]
    fn as_number() -> &'static PyNumberMethods;

    fn extend_slots(slots: &mut PyTypeSlots) {
        slots.as_number.copy_from(Self::as_number());
    }

    fn clone_exact(_zelf: &Py<Self>, _vm: &VirtualMachine) -> PyRef<Self> {
        // not all AsNumber requires this implementation.
        unimplemented!()
    }

    #[inline]
    #[must_use]
    fn number_downcast(num: PyNumber<'_>) -> &Py<Self> {
        unsafe { num.obj.downcast_unchecked_ref() }
    }

    #[inline]
    fn number_downcast_exact(num: PyNumber<'_>, vm: &VirtualMachine) -> PyRef<Self> {
        if let Some(zelf) = num.downcast_ref_if_exact::<Self>(vm) {
            zelf.to_owned()
        } else {
            Self::clone_exact(Self::number_downcast(num), vm)
        }
    }
}

#[pyclass]
pub trait Iterable: PyPayload {
    #[pyslot]
    fn slot_iter(zelf: PyObjectRef, vm: &VirtualMachine) -> PyResult {
        let zelf = zelf
            .downcast()
            .map_err(|_| vm.new_type_error("unexpected payload for __iter__"))?;
        Self::iter(zelf, vm)
    }

    fn iter(zelf: PyRef<Self>, vm: &VirtualMachine) -> PyResult;

    fn extend_slots(_slots: &mut PyTypeSlots) {}
}

// `Iterator` fits better, but to avoid confusion with rust core::iter::Iterator
#[pyclass(with(Iterable))]
pub trait IterNext: PyPayload + Iterable {
    #[pyslot]
    fn slot_iternext(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<PyIterReturn> {
        let zelf = zelf
            .downcast_ref()
            .ok_or_else(|| vm.new_type_error("unexpected payload for __next__"))?;
        Self::next(zelf, vm)
    }

    fn next(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<PyIterReturn>;
}

pub trait SelfIter: PyPayload {}

impl<T> Iterable for T
where
    T: SelfIter,
{
    #[cold]
    fn slot_iter(zelf: PyObjectRef, vm: &VirtualMachine) -> PyResult {
        let repr = zelf.repr(vm)?;
        unreachable!("slot must be overridden for {}", repr.as_wtf8());
    }

    #[cold]
    fn iter(_zelf: PyRef<Self>, _vm: &VirtualMachine) -> PyResult {
        unreachable!("slot_iter is implemented");
    }

    fn extend_slots(slots: &mut PyTypeSlots) {
        let prev = slots.iter.swap(Some(self_iter));
        debug_assert!(prev.is_some()); // slot_iter would be set
    }
}

/// Extract the raw address of a function pointer as `usize` without
/// triggering miri's "pointer not dereferenceable" UB.
///
/// The standard `fn_ptr as usize` cast goes through `FnPtr::addr()`
/// which attempts to dereference the function pointer's provenance —
/// miri considers this UB for function items. `transmute_copy` bypasses
/// that path and reads the address as plain integer bytes.
///
/// The result is suitable for identity comparison only: two function
/// pointers with the same address are the same function. The converse
/// is not always guaranteed (the compiler may merge identical function
/// bodies), but this matches CPython's slot comparison semantics.
#[inline(always)]
pub(crate) fn fn_addr<T: Copy>(f: T) -> usize {
    assert!(
        core::mem::size_of::<T>() == core::mem::size_of::<usize>(),
        "fn_addr: T must be pointer-sized"
    );
    unsafe { core::mem::transmute_copy::<T, usize>(&f) }
}

#[cfg(test)]
mod tests {
    #[cfg(debug_assertions)]
    #[test]
    fn created_with_flags_bit_roundtrips() {
        use super::{AtomicPyTypeFlags, PyTypeFlags};

        let flags = PyTypeFlags::from_element(PyTypeFlags::_CREATED_WITH_FLAGS);
        assert!(flags.contains(&PyTypeFlags::_CREATED_WITH_FLAGS));
        let atomic = AtomicPyTypeFlags::from_plain(flags);
        assert!(atomic.contains(&PyTypeFlags::_CREATED_WITH_FLAGS));
    }
}
