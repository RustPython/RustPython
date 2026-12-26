use super::{
    PyAnyDict, PyClassMethod, PyDict, PyDictRef, PyList, PyStaticMethod, PyStr, PyStrInterned,
    PyStrRef, PyTupleRef, PyUtf8StrRef, PyWeak, mappingproxy::PyMappingProxy, object, union_,
};
use crate::{
    AsObject, Context, Py, PyAtomicRef, PyObject, PyObjectRef, PyPayload, PyRef, PyResult,
    TryFromObject, VirtualMachine,
    builtins::{
        PyBaseExceptionRef,
        descriptor::{
            MemberAccess, MemberKind, PyDescriptorOwned, PyMemberDef, PyMemberDescriptor,
            PyMemberFlags,
        },
        function::{PyCellRef, PyFunction},
        tuple::{IntoPyTuple, PyTuple},
    },
    class::{NativeOperators, PyClassDef, PyClassImpl, StaticType},
    common::{
        borrow::BorrowedValue,
        lock::{OnceCell, PyMutex, PyRwLock, PyRwLockReadGuard},
    },
    function::{
        ArgumentError, FromArgs, FuncArgs, ItemDoc, KwArgs, Param, PyMethodDef, PySetterValue,
        db_doc,
    },
    object::{Traverse, TraverseFn},
    protocol::{PyIterReturn, PyNumberMethods},
    types::{
        AsNumber, CSlots, Callable, Constructor, GetAttr, Initializer, OwnedCSlots, PyTypeFlags,
        PyTypeSlots, SLOT_DEFS, SetAttr, TypeDataRef, TypeDataRefMut, TypeDataSlot, VectorCallFunc,
    },
};
use core::{
    any::Any,
    borrow::Borrow,
    cell::Cell,
    ops::Deref,
    pin::Pin,
    sync::atomic::{AtomicBool, AtomicPtr, AtomicU16, AtomicU32, Ordering},
};
use indexmap::{IndexMap, map::Entry};
use itertools::Itertools;
use num_traits::ToPrimitive;
use rustpython_common::wtf8::{Wtf8Buf, wtf8_concat};
use std::collections::HashSet;

pub(crate) type PyTypeTupleRef = PyRef<PyTuple<PyTypeRef>>;

pub(crate) struct CommonTypeDescriptors {
    dict: PyRef<super::PyGetSet>,
    weakref: PyRef<super::PyGetSet>,
}

impl CommonTypeDescriptors {
    pub(crate) fn new(ctx: &Context) -> Self {
        // These descriptors operate on the instance's layout, not the class
        // that first exposes them. Keeping object as their owner also lets an
        // annotation closure retain a class namespace without retaining the class.
        let dict = super::PyGetSet::new("__dict__", ctx.types.object_type, ctx)
            .with_get(subtype_get_dict)
            .with_set(subtype_set_dict)
            .with_doc(ItemDoc::static_text("dictionary for instance variables"));
        let weakref = super::PyGetSet::new("__weakref__", ctx.types.object_type, ctx)
            .with_get(subtype_get_weakref)
            .with_doc(ItemDoc::static_text(
                "list of weak references to the object",
            ));
        Self {
            dict: ctx.new_pyref(dict),
            weakref: ctx.new_pyref(weakref),
        }
    }
}

#[pyclass(module = false, name = "type", traverse = "manual")]
pub struct PyType {
    // tp_base. Written under the type lock (see `set___bases__`); read lock-free.
    #[pymember(name = "__base__", doc = false)]
    pub base: PyAtomicRef<Option<Self>>,
    pub bases: PyRwLock<PyTypeTupleRef>,
    // Downcasts read this, so every entry must be a class whose native payload
    // is a prefix of the payload of the instances (see `mro_check`).
    pub(crate) mro: PyRwLock<Vec<PyTypeRef>>,
    pub subclasses: PyRwLock<Vec<PyRef<PyWeak>>>,
    pub attributes: TypeNamespace,
    #[pymember(name = "__itemsize__", path = "itemsize")]
    #[pymember(name = "__basicsize__", path = "basicsize")]
    #[pymember(name = "__flags__", path = "flags")]
    pub slots: PyTypeSlots,
    pub heaptype_ext: Option<Pin<Box<HeapTypeExt>>>,
    /// 0 = heap type of one interpreter. 1-based index into `StaticTypesState` /
    /// the process-wide managed-static table. Analog of `_Py_TPFLAGS_STATIC_BUILTIN` plus the
    /// index stored in `tp_subclasses`.
    pub static_type_index: AtomicU32,
    /// Type version tag for inline caching. 0 means unassigned/invalidated.
    pub tp_version_tag: AtomicU32,
    /// CPython-compatible permanent cache exclusion state. Currently only zero
    /// and ATTR_CACHE_UNUSED are used; per-type version budgeting is not implemented.
    pub(crate) tp_versions_used: AtomicU16,
}

/// Monotonic counter for type version tags. Once it reaches `u32::MAX`,
/// version assignment returns 0 permanently, disabling new inline-cache
/// entries but not invalidating correctness (cache misses fall back to the
/// generic path).
static NEXT_TYPE_VERSION: AtomicU32 = AtomicU32::new(1);

/// Analog of `managed_static_type_state`: this interpreter's subclass list,
/// `tp_dict`, and `tp_weaklist` for one static type.
pub(crate) struct ManagedStaticTypeState {
    ready: AtomicBool,
    subclasses: PyRwLock<Vec<PyRef<PyWeak>>>,
    /// Unique-initialized to a live dict before `ready` is published;
    /// afterwards only interior-mutated through `TypeNamespace`.
    attributes: OnceCell<TypeNamespace>,
    /// Per-interpreter list of weakrefs to this static type (`tp_weaklist`).
    pub(crate) weaklist: crate::object::WeakRefList,
}

impl ManagedStaticTypeState {
    fn namespace_dict(&self) -> Option<&Py<PyDict>> {
        self.ready
            .load(Ordering::Acquire)
            .then(|| self.attributes.get()?.as_dict())?
    }
}

impl Default for ManagedStaticTypeState {
    fn default() -> Self {
        Self {
            ready: AtomicBool::new(false),
            subclasses: PyRwLock::default(),
            attributes: OnceCell::new(),
            weaklist: crate::object::WeakRefList::default(),
        }
    }
}

/// Bucket `k` holds `2^k` slots. 32 buckets cover every `u32` index.
const STATIC_TYPE_BUCKETS: usize = 32;

#[inline]
fn static_type_bucket(i: usize) -> (usize, usize) {
    let n = i + 1;
    let bucket = (usize::BITS - n.leading_zeros() - 1) as usize;
    let offset = n - (1 << bucket);
    (bucket, offset)
}

/// Per-interpreter managed static types, indexed by `PyType.static_type_index - 1`.
///
/// Append-only segmented table: a read of an existing slot is atomic loads
/// only. A missing bucket is allocated under `grow` and never moved or freed
/// until this state drops.
pub(crate) struct StaticTypesState {
    buckets: [AtomicPtr<ManagedStaticTypeState>; STATIC_TYPE_BUCKETS],
    grow: PyMutex<()>,
    pub(crate) cache: TypeCache,
}

impl Default for StaticTypesState {
    fn default() -> Self {
        Self {
            buckets: [const { AtomicPtr::new(core::ptr::null_mut()) }; STATIC_TYPE_BUCKETS],
            grow: PyMutex::new(()),
            cache: TypeCache::default(),
        }
    }
}

impl Drop for StaticTypesState {
    fn drop(&mut self) {
        // Plain embedding drop and bootstrap unwind need not run finalize_ex.
        // Unlink across all buckets before any slot referenced by a node is freed.
        self.clear_weakrefs();
        for (bucket, cell) in self.buckets.iter_mut().enumerate() {
            let ptr = *cell.get_mut();
            if !ptr.is_null() {
                let len = 1 << bucket;
                // SAFETY: we allocated this bucket with `Box::into_raw` of
                // length `len`, and no other owner remains.
                drop(unsafe { Box::from_raw(core::ptr::slice_from_raw_parts_mut(ptr, len)) });
            }
        }
    }
}

impl StaticTypesState {
    /// Slot for `index` (1-based). Existing slots are lock-free.
    #[inline]
    pub(crate) fn slot(&self, index: u32) -> &ManagedStaticTypeState {
        debug_assert!(index != 0);
        let i = (index - 1) as usize;
        let (bucket, offset) = static_type_bucket(i);
        let ptr = self.buckets[bucket].load(Ordering::Acquire);
        if ptr.is_null() {
            return self.slot_slow(bucket, offset);
        }
        // SAFETY: the bucket is never freed until `StaticTypesState` drops.
        unsafe { &*ptr.add(offset) }
    }

    #[cold]
    fn slot_slow(&self, bucket: usize, offset: usize) -> &ManagedStaticTypeState {
        let _guard = self.grow.lock();
        let mut ptr = self.buckets[bucket].load(Ordering::Acquire);
        if ptr.is_null() {
            let len = 1 << bucket;
            let mut entries = Vec::with_capacity(len);
            entries.resize_with(len, ManagedStaticTypeState::default);
            ptr = Box::into_raw(entries.into_boxed_slice()) as *mut ManagedStaticTypeState;
            self.buckets[bucket].store(ptr, Ordering::Release);
        }
        // SAFETY: the bucket is never freed until `StaticTypesState` drops.
        unsafe { &*ptr.add(offset) }
    }

    fn for_each_slot(&self, mut f: impl FnMut(usize, &ManagedStaticTypeState)) {
        for (bucket, cell) in self.buckets.iter().enumerate() {
            let ptr = cell.load(Ordering::Acquire);
            if ptr.is_null() {
                continue;
            }
            let len = 1 << bucket;
            // SAFETY: the bucket is never freed until `StaticTypesState` drops.
            let slots = unsafe { core::slice::from_raw_parts(ptr, len) };
            for (offset, slot) in slots.iter().enumerate() {
                f(len - 1 + offset, slot);
            }
        }
    }

    fn for_each_slot_rev(&self, mut f: impl FnMut(&ManagedStaticTypeState)) {
        for (bucket, cell) in self.buckets.iter().enumerate().rev() {
            let ptr = cell.load(Ordering::Acquire);
            if ptr.is_null() {
                continue;
            }
            let len = 1 << bucket;
            // SAFETY: the bucket is never freed until `StaticTypesState` drops.
            let slots = unsafe { core::slice::from_raw_parts(ptr, len) };
            for slot in slots.iter().rev() {
                f(slot);
            }
        }
    }

    pub(crate) fn clear_subclasses(&self) {
        self.for_each_slot(|_, slot| {
            slot.subclasses.write().clear();
        });
    }

    pub(crate) fn clear_attributes(&self) {
        self.for_each_slot_rev(|slot| {
            if let Some(dict) = slot.namespace_dict() {
                dict.clear();
            }
        });
    }

    /// Clear the attributes of the static types whose attributes Python code
    /// can set. The other static types stay usable, and Python code can run
    /// afterwards.
    pub(crate) fn clear_mutable_attributes(&self, vm: &VirtualMachine) {
        self.for_each_slot(|index, slot| {
            let Some(dict) = slot.namespace_dict() else {
                return;
            };
            let typ = managed_static_runtime().types.lock()[index].typ;
            let Some(typ) =
                typ.filter(|typ| !typ.slots.flags.has_feature(PyTypeFlags::IMMUTABLETYPE))
            else {
                return;
            };
            // As when setting one attribute: invalidate cached lookups before
            // the change, and drop the old values outside the type lock.
            let old: Vec<_> = PyType::with_type_lock(vm, || {
                typ.modified_inner();
                let old = dict.into_iter().collect();
                dict.clear();
                old
            });
            drop(old);
        });
    }

    /// `_PyStaticType_ClearWeakRefs`: unlink leftover weakrefs to static types
    /// without taking or running callbacks.
    pub(crate) fn clear_weakrefs(&self) {
        self.for_each_slot(|index, slot| {
            if slot.weaklist.is_empty() {
                return;
            }
            let typ = {
                let table = managed_static_runtime().types.lock();
                table[index]
                    .typ
                    .expect("a static weakref has a registered type")
            };
            slot.weaklist.clear_refs_no_callbacks(typ.as_object());
        });
    }
}

#[derive(Default)]
struct ManagedStaticRecord {
    typ: Option<&'static Py<PyType>>,
    /// Heap types created with no current interpreter that subclass `typ`.
    heap_subclasses: Vec<PyRef<PyWeak>>,
    populate: Option<fn(&'static Context, &'static Py<PyType>, &NativeOperators)>,
    operators: Option<NativeOperators>,
}

struct ManagedStaticRuntime {
    next_index: AtomicU32,
    types: PyMutex<Vec<ManagedStaticRecord>>,
}

fn managed_static_runtime() -> &'static ManagedStaticRuntime {
    rustpython_common::static_cell! {
        static RUNTIME: ManagedStaticRuntime;
    }
    RUNTIME.get_or_init(|| ManagedStaticRuntime {
        next_index: AtomicU32::new(1),
        types: PyMutex::new(Vec::new()),
    })
}

fn as_static_type(typ: &Py<PyType>) -> &'static Py<PyType> {
    // SAFETY: static types are immortal and stored in a StaticCell or TypeZoo.
    unsafe { &*(typ as *const Py<PyType>) }
}

// CPython _Py_ATTR_CACHE_UNUSED (Include/cpython/object.h).
const ATTR_CACHE_UNUSED: u16 = 30_000;

const MANAGED_DICT_FLAGS: PyTypeFlags =
    PyTypeFlags::from_slice(&[PyTypeFlags::HAS_DICT, PyTypeFlags::MANAGED_DICT]);

const MANAGED_DICT_INLINE_FLAGS: PyTypeFlags = PyTypeFlags::from_slice(&[
    PyTypeFlags::HAS_DICT,
    PyTypeFlags::MANAGED_DICT,
    PyTypeFlags::INLINE_VALUES,
]);

const WEAKREF_FLAGS: PyTypeFlags =
    PyTypeFlags::from_slice(&[PyTypeFlags::HAS_WEAKREF, PyTypeFlags::MANAGED_WEAKREF]);

// Method cache (type_cache / MCACHE): direct-mapped cache keyed by
// (tp_version_tag, interned_name_ptr).
//
// Uses a lock-free SeqLock pattern for the read/write protocol:
//  - Readers validate sequence/version/name before and after the value read.
//  - Writers bracket updates with sequence odd/even transitions.
// No mutex needed on the hot path (cache hit).

const TYPE_CACHE_SIZE_EXP: u32 = 12;
const TYPE_CACHE_SIZE: usize = 1 << TYPE_CACHE_SIZE_EXP;
const TYPE_CACHE_MASK: usize = TYPE_CACHE_SIZE - 1;

struct TypeCacheEntry {
    /// Sequence lock (odd = write in progress, even = quiescent).
    sequence: AtomicU32,
    /// tp_version_tag at cache time. 0 = empty/invalid.
    version: AtomicU32,
    /// Interned attribute name pointer (pointer equality check).
    name: AtomicPtr<PyStrInterned>,
    /// Cached lookup result as raw pointer. null = empty.
    /// The cache holds a **borrowed** pointer (no refcount increment).
    /// Safety: version tags are never reused, readers validate the current
    /// type version, and published values use QSBR-delayed reclamation.
    /// `TypeCache::clear()` still nullifies all entries during GC.
    /// Types are always part of reference cycles (via `mro` self-reference)
    /// so they are always collected by the cyclic GC (never refcount-freed).
    value: AtomicPtr<PyObject>,
}

// SAFETY: TypeCacheEntry is thread-safe:
// - All fields use atomic operations
// - Value pointer is valid as long as version matches (SeqLock pattern)
// - PyObjectRef uses atomic reference counting
unsafe impl Send for TypeCacheEntry {}
unsafe impl Sync for TypeCacheEntry {}

impl TypeCacheEntry {
    fn new() -> Self {
        Self {
            sequence: AtomicU32::new(0),
            version: AtomicU32::new(0),
            name: AtomicPtr::new(core::ptr::null_mut()),
            value: AtomicPtr::new(core::ptr::null_mut()),
        }
    }

    #[inline]
    fn begin_write(&self) {
        let mut seq = self.sequence.load(Ordering::Acquire);
        loop {
            while (seq & 1) != 0 {
                core::hint::spin_loop();
                seq = self.sequence.load(Ordering::Acquire);
            }
            match self.sequence.compare_exchange_weak(
                seq,
                seq.wrapping_add(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    core::sync::atomic::fence(Ordering::Release);
                    break;
                }
                Err(observed) => {
                    core::hint::spin_loop();
                    seq = observed;
                }
            }
        }
    }

    #[inline]
    fn end_write(&self) {
        self.sequence.fetch_add(1, Ordering::Release);
    }

    #[inline]
    fn begin_read(&self) -> u32 {
        let mut sequence = self.sequence.load(Ordering::Acquire);
        while (sequence & 1) != 0 {
            core::hint::spin_loop();
            sequence = self.sequence.load(Ordering::Acquire);
        }
        sequence
    }

    #[inline]
    fn end_read(&self, previous: u32) -> bool {
        core::sync::atomic::fence(Ordering::Acquire);
        self.sequence.load(Ordering::Relaxed) == previous
    }

    #[inline]
    fn matching_version(&self, type_version: &AtomicU32) -> Option<u32> {
        let entry_version = self.version.load(Ordering::Acquire);
        let type_version = type_version.load(Ordering::Acquire);
        // Invalidation can clear both versions after the reader selected an
        // entry. Zero never identifies a cached result, even when they match.
        (entry_version != 0 && entry_version == type_version).then_some(entry_version)
    }

    /// Null out the cached value pointer.
    /// Caller must ensure no concurrent reads can observe this entry
    /// (version should be set to 0 first).
    fn clear_value(&self) {
        self.value.store(core::ptr::null_mut(), Ordering::Relaxed);
    }
}

/// Borrowed lookup results never leave the interpreter that owns their
/// namespace. Type version tags remain globally unique.
pub(crate) struct TypeCache {
    entries: Box<[TypeCacheEntry]>,
    clearing: AtomicBool,
}

impl Default for TypeCache {
    fn default() -> Self {
        Self {
            entries: (0..TYPE_CACHE_SIZE)
                .map(|_| TypeCacheEntry::new())
                .collect(),
            clearing: AtomicBool::new(false),
        }
    }
}

/// MCACHE_HASH: XOR of version and name pointer hash, masked to cache size.
#[inline]
fn type_cache_hash(version: u32, name: &'static PyStrInterned) -> usize {
    let name_hash = (name as *const PyStrInterned as usize >> 3) as u32;
    ((version ^ name_hash) as usize) & TYPE_CACHE_MASK
}

impl TypeCache {
    /// Clear all method cache entries (_PyType_ClearCache).
    /// Called during GC collection to nullify borrowed pointers before
    /// the collector breaks cycles.
    ///
    /// Sets `clearing` to suppress cache re-population during the
    /// entire operation, preventing concurrent lookups from repopulating
    /// entries while we're clearing them.
    pub(crate) fn clear(&self) {
        self.clearing.store(true, Ordering::Release);
        for entry in &self.entries {
            entry.begin_write();
            entry.version.store(0, Ordering::Release);
            entry.clear_value();
            entry.end_write();
        }
        self.clearing.store(false, Ordering::Release);
    }

    /// A vanished fork writer may have left its sequence odd.
    #[cfg(all(feature = "host_env", unix))]
    pub(crate) unsafe fn after_fork(&self) {
        for entry in &self.entries {
            if (entry.sequence.load(Ordering::Relaxed) & 1) == 0 {
                continue;
            }
            entry.value.store(core::ptr::null_mut(), Ordering::Relaxed);
            entry.name.store(core::ptr::null_mut(), Ordering::Relaxed);
            entry.version.store(0, Ordering::Relaxed);
            entry.sequence.store(0, Ordering::Relaxed);
        }
        self.clearing.store(false, Ordering::Relaxed);
    }
}

unsafe impl crate::object::Traverse for PyType {
    fn traverse(&self, tracer_fn: &mut crate::object::TraverseFn<'_>) {
        if let Some(base) = self.base.deref() {
            tracer_fn(base.as_object());
        }
        // Skip when a writer holds `bases` (same rule as `Traverse for PyRwLock`).
        if let Some(bases) = self.bases.try_read_recursive() {
            tracer_fn(bases.as_untyped().as_object());
        }
        self.mro.traverse(tracer_fn);
        self.subclasses.traverse(tracer_fn);
        self.attributes.traverse(tracer_fn);
        if let Some(ext) = self.heaptype_ext.as_ref() {
            ext.specialization_cache.traverse(tracer_fn);
            ext.type_data.traverse(tracer_fn);
        }
    }

    /// type_clear: break reference cycles in type objects
    fn clear(&mut self, out: &mut Vec<crate::PyObjectRef>) {
        // SAFETY: tp_clear runs with exclusive access to the type object.
        if let Some(base) = unsafe { self.base.swap(None) } {
            out.push(base.into());
        }
        // Clone the empty tuple before taking the write lock: `object`'s
        // `bases` is this same lock, and `.read()` while exclusive panics
        // on CellRwLock (and hangs on parking_lot).
        let empty = object::PyBaseObject::static_type().bases.read().clone();
        if let Some(mut bases) = self.bases.try_write() {
            let old_bases = core::mem::replace(&mut *bases, empty);
            out.push(old_bases.into_untyped().into());
        }
        if let Some(mut guard) = self.mro.try_write() {
            for typ in guard.drain(..) {
                out.push(typ.into());
            }
        }
        if let Some(mut guard) = self.subclasses.try_write() {
            for weak in guard.drain(..) {
                out.push(weak.into());
            }
        }
        self.attributes.drain_into(out);
        if let Some(ext) = self.heaptype_ext.as_ref() {
            ext.specialization_cache.clear_into(out);
            if let Some(mut data) = ext.type_data.try_write()
                && let Some(data) = data.as_mut()
            {
                data.clear(out);
            }
        }
    }
}

// PyHeapTypeObject in CPython
pub struct HeapTypeExt {
    pub name: PyRwLock<PyUtf8StrRef>,
    pub qualname: PyRwLock<PyStrRef>,
    pub slots: Option<PyRef<PyTuple<PyStrRef>>>,
    pub type_data: PyRwLock<Option<TypeDataSlot>>,
    /// The C slot table this type owns, once an extension has filled one in.
    /// Types that inherit from it point at this same table.
    pub(crate) c_slots: PyRwLock<Option<OwnedCSlots>>,
    pub specialization_cache: TypeSpecializationCache,
    /// The interpreter this type was created in, or `None` for the types the
    /// shared context builds before any interpreter exists.
    pub interpreter_id: Option<i64>,
}

impl HeapTypeExt {
    /// The interpreter a type created right now belongs to.
    fn creating_interpreter_id() -> Option<i64> {
        crate::vm::thread::try_with_current_vm(|vm| vm.state.interpreter_id)
    }
}

pub struct TypeSpecializationCache {
    pub init: PyAtomicRef<Option<PyFunction>>,
    pub init_version: AtomicU32,
    pub getitem: PyAtomicRef<Option<PyFunction>>,
    pub getitem_version: AtomicU32,
}

impl TypeSpecializationCache {
    fn new() -> Self {
        Self {
            init: PyAtomicRef::from(None::<PyRef<PyFunction>>),
            init_version: AtomicU32::new(0),
            getitem: PyAtomicRef::from(None::<PyRef<PyFunction>>),
            getitem_version: AtomicU32::new(0),
        }
    }

    #[inline]
    fn swap_init(&self, new_init: Option<PyRef<PyFunction>>) {
        if let Some(new) = &new_init {
            new.as_object().mark_cache_published();
        }
        // SAFETY: reclamation of published objects is deferred via QSBR;
        // racing load_owned readers never touch freed memory.
        let old = unsafe { self.init.swap(new_init) };
        if let Some(old) = old {
            // Dropping may run arbitrary Python; defer past the type lock.
            rustpython_common::refcount::try_defer_drop(move || drop(old));
        }
    }

    #[inline]
    fn swap_getitem(&self, new_getitem: Option<PyRef<PyFunction>>) {
        if let Some(new) = &new_getitem {
            new.as_object().mark_cache_published();
        }
        // SAFETY: as in swap_init.
        let old = unsafe { self.getitem.swap(new_getitem) };
        if let Some(old) = old {
            rustpython_common::refcount::try_defer_drop(move || drop(old));
        }
    }

    #[inline]
    fn invalidate_for_type_modified(&self) {
        self.swap_init(None);
        self.init_version.store(0, Ordering::Release);
        self.swap_getitem(None);
        self.getitem_version.store(0, Ordering::Release);
    }

    fn traverse(&self, tracer_fn: &mut TraverseFn<'_>) {
        if let Some(init) = self.init.deref() {
            tracer_fn(init.as_object());
        }
        if let Some(getitem) = self.getitem.deref() {
            tracer_fn(getitem.as_object());
        }
    }

    fn clear_into(&self, out: &mut Vec<PyObjectRef>) {
        let old_init = unsafe { self.init.swap(None) };
        if let Some(old_init) = old_init {
            out.push(old_init.into());
        }
        self.init_version.store(0, Ordering::Release);
        let old_getitem = unsafe { self.getitem.swap(None) };
        if let Some(old_getitem) = old_getitem {
            out.push(old_getitem.into());
        }
        self.getitem_version.store(0, Ordering::Release);
    }
}

pub type PyTypeRef = PyRef<PyType>;

cfg_select! {
    feature = "threading" => {
        unsafe impl Send for PyType {}
        unsafe impl Sync for PyType {}
    }
    _ => {}
}

/// For attributes we do not use a dict, but an IndexMap, which is an Hash Table
/// that maintains order and is compatible with the standard HashMap  This is probably
/// faster and only supports strings as keys.
pub(crate) type PyAttributes =
    IndexMap<&'static PyStrInterned, PyObjectRef, rapidhash::quality::RandomState>;

unsafe impl Traverse for PyAttributes {
    fn traverse(&self, tracer_fn: &mut TraverseFn<'_>) {
        self.values().for_each(|v| v.traverse(tracer_fn));
    }
}

/// A type's namespace, `tp_dict`.
///
/// Types created while an interpreter is running own a real dict, so the object
/// `__classdictcell__` hands to annotation scopes is the type's own storage.
/// The types `Context::genesis` builds cannot have one: hashing a string needs
/// a VM and none exists yet, so they keep an interned-key map instead.
pub enum TypeNamespace {
    Attributes(PyRwLock<PyAttributes>),
    Dict(PyDictRef),
}

unsafe impl Traverse for TypeNamespace {
    fn traverse(&self, tracer_fn: &mut TraverseFn<'_>) {
        match self {
            Self::Attributes(attrs) => {
                if let Some(attrs) = attrs.try_read_recursive() {
                    attrs.traverse(tracer_fn);
                }
            }
            Self::Dict(dict) => tracer_fn(dict.as_object()),
        }
    }
}

impl Default for TypeNamespace {
    fn default() -> Self {
        Self::Attributes(PyRwLock::default())
    }
}

impl From<PyAttributes> for TypeNamespace {
    fn from(attrs: PyAttributes) -> Self {
        Self::Attributes(PyRwLock::new(attrs))
    }
}

impl TypeNamespace {
    /// The namespace as a dict, for the types that have one.
    pub fn as_dict(&self) -> Option<&Py<PyDict>> {
        match self {
            Self::Attributes(_) => None,
            Self::Dict(dict) => Some(dict),
        }
    }

    /// Return the live dictionary, or materialize a native namespace snapshot.
    pub(crate) fn to_dict(&self, vm: &VirtualMachine) -> PyResult<PyDictRef> {
        if let Some(dict) = self.as_dict() {
            // Views, iterators, and callbacks must use the actual namespace.
            return Ok(dict.to_owned());
        }
        // Native namespaces without a backing Python dictionary still need a
        // snapshot, but must not bypass dict key callbacks.
        Ok(PyDict::from_attributes(self.attributes(&vm.ctx), vm)?.into_ref(&vm.ctx))
    }

    /// Look up the original key without suppressing hash or equality errors.
    pub(crate) fn get_item_opt(
        &self,
        key: &PyObject,
        vm: &VirtualMachine,
    ) -> PyResult<Option<PyObjectRef>> {
        if matches!(self, Self::Attributes(_))
            && let Some(name) = key.downcast_ref_if_exact::<PyStr>(vm)
        {
            // Native map keys are exact interned strings, so this combination
            // cannot invoke Python callbacks and does not need a dict snapshot.
            return Ok(vm.ctx.interned_str(name).and_then(|name| self.get(name)));
        }
        // Heap dictionaries can contain arbitrary keys and non-interned names.
        // Preserve the original object even when it has a string payload.
        self.to_dict(vm)?.inner_getitem_opt(key, vm)
    }

    /// Build a dict-backed namespace holding `attrs`, or fall back to an
    /// interned-key map when no VM is running to hash the keys with.
    fn new(attrs: PyAttributes, ctx: &Context) -> Self {
        let built = crate::vm::thread::try_with_current_vm(|vm| {
            let dict = ctx.new_dict();
            for (key, value) in &attrs {
                dict.set_item(*key, value.clone(), vm)?;
            }
            PyResult::Ok(dict)
        });
        match built {
            Some(Ok(dict)) => Self::Dict(dict),
            _ => attrs.into(),
        }
    }

    pub fn get(&self, name: &'static PyStrInterned) -> Option<PyObjectRef> {
        match self {
            Self::Attributes(attrs) => attrs.read().get(name).cloned(),
            Self::Dict(dict) => dict_get(dict, name),
        }
    }

    pub fn contains(&self, name: &'static PyStrInterned) -> bool {
        match self {
            Self::Attributes(attrs) => attrs.read().contains_key(name),
            Self::Dict(dict) => {
                match crate::vm::thread::try_with_current_vm(|vm| dict.contains_key(name, vm)) {
                    Some(found) => found,
                    None => dict_get(dict, name).is_some(),
                }
            }
        }
    }

    /// Bind `name` to `value`, dropping whatever it displaced.
    pub fn set(&self, name: &'static PyStrInterned, value: PyObjectRef) {
        drop(self.insert(name, value));
    }

    /// Bind `name` to `value` and hand back what it displaced, so the caller
    /// can decide where the old value is dropped.
    pub fn insert(&self, name: &'static PyStrInterned, value: PyObjectRef) -> Option<PyObjectRef> {
        match self {
            Self::Attributes(attrs) => attrs.write().insert(name, value),
            Self::Dict(dict) => {
                let previous = dict_get(dict, name);
                if let Some(Err(_)) | None =
                    crate::vm::thread::try_with_current_vm(|vm| dict.set_item(name, value, vm))
                {
                    debug_assert!(false, "type namespace write without a running VM");
                }
                previous
            }
        }
    }

    pub fn remove(&self, name: &'static PyStrInterned) -> Option<PyObjectRef> {
        match self {
            Self::Attributes(attrs) => attrs.write().shift_remove(name),
            Self::Dict(dict) => {
                let previous = dict_get(dict, name)?;
                crate::vm::thread::try_with_current_vm(|vm| dict.del_item(name, vm).ok());
                Some(previous)
            }
        }
    }

    /// The namespace contents in insertion order.
    pub fn entries(&self) -> Vec<(PyObjectRef, PyObjectRef)> {
        match self {
            Self::Attributes(attrs) => attrs
                .read()
                .iter()
                .map(|(name, value)| ((*name).to_object(), value.clone()))
                .collect(),
            Self::Dict(dict) => dict.into_iter().collect(),
        }
    }

    /// The namespace keyed by interned name; dict keys that are not strings
    /// are left out, since `PyAttributes` has nowhere to put them.
    pub fn attributes(&self, ctx: &Context) -> PyAttributes {
        match self {
            Self::Attributes(attrs) => attrs.read().clone(),
            Self::Dict(dict) => dict
                .into_iter()
                .filter_map(|(key, value)| {
                    let key = key.downcast_ref::<PyStr>()?;
                    Some((ctx.intern_str(key.as_wtf8()), value))
                })
                .collect(),
        }
    }

    /// The interned names in the namespace; dict keys that are not strings are
    /// left out.
    pub fn interned_names(&self, ctx: &Context) -> Vec<&'static PyStrInterned> {
        match self {
            Self::Attributes(attrs) => attrs.read().keys().copied().collect(),
            Self::Dict(dict) => dict
                .into_iter()
                .filter_map(|(key, _)| {
                    let key = key.downcast_ref::<PyStr>()?;
                    Some(ctx.intern_str(key.as_wtf8()))
                })
                .collect(),
        }
    }

    /// Empty the namespace, handing the values to the caller. Used by tp_clear.
    fn drain_into(&mut self, out: &mut Vec<PyObjectRef>) {
        match self {
            Self::Attributes(attrs) => {
                if let Some(mut guard) = attrs.try_write() {
                    out.extend(guard.drain(..).map(|(_, value)| value));
                }
            }
            Self::Dict(dict) => {
                out.extend((&**dict).into_iter().map(|(_, value)| value));
                Py::<PyDict>::clear(dict);
            }
        }
    }
}

/// Look a name up in a dict-backed namespace. Falls back to a scan when no VM
/// is running, since hashing the key needs one.
fn dict_get(dict: &Py<PyDict>, name: &'static PyStrInterned) -> Option<PyObjectRef> {
    match crate::vm::thread::try_with_current_vm(|vm| dict.get_item_opt(name, vm)) {
        Some(found) => found.ok().flatten(),
        None => dict
            .into_iter()
            .find(|(key, _)| {
                key.downcast_ref::<PyStr>()
                    .is_some_and(|key| key.as_wtf8() == name.as_wtf8())
            })
            .map(|(_, value)| value),
    }
}

impl core::fmt::Display for PyType {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Display::fmt(&self.name(), f)
    }
}

impl core::fmt::Debug for PyType {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "[PyType {}]", self.name())
    }
}

impl PyPayload for PyType {
    #[inline]
    fn class(ctx: &Context) -> &'static Py<PyType> {
        ctx.types.type_type
    }
}

/// The name a class is built under, which the namespace it is built from may
/// carry and which is faulted for not being a string. = type_new_set_attrs
fn downcast_qualname(value: PyObjectRef, vm: &VirtualMachine) -> PyResult<PyRef<PyStr>> {
    match value.downcast::<PyStr>() {
        Ok(value) => Ok(value),
        Err(value) => Err(vm.new_type_error(format!(
            "type __qualname__ must be a str, not {}",
            value.class().name()
        ))),
    }
}

fn is_subtype_with_mro(a_mro: &[PyTypeRef], a: &Py<PyType>, b: &Py<PyType>) -> bool {
    if a_mro.is_empty() {
        let mut current = Some(a);
        while let Some(typ) = current {
            if typ.is(b) {
                return true;
            }
            current = typ.base.deref();
        }
        return false;
    }
    a_mro.iter().any(|item| item.is(b))
}

impl PyType {
    #[inline]
    fn with_type_lock<R>(vm: &VirtualMachine, f: impl FnOnce() -> R) -> R {
        // Drops deferred via try_defer_drop inside the critical section run
        // after the guard is released, outside the lock.
        //
        // The lock is reentrant on the same thread so a custom mro() can
        // assign __bases__ (and re-enter here) without deadlocking.
        thread_local! {
            static HELD: Cell<bool> = const { Cell::new(false) };
        }
        rustpython_common::refcount::with_deferred_drops(|| {
            HELD.with(|held| {
                if held.get() {
                    f()
                } else {
                    let _guard = vm.state.type_mutex.lock();
                    held.set(true);
                    let result = f();
                    held.set(false);
                    result
                }
            })
        })
    }

    pub(crate) fn alloc_static_type_index() -> u32 {
        managed_static_runtime()
            .next_index
            .fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) fn register_as_managed_static(typ: &Py<Self>) {
        let typ = as_static_type(typ);
        let index = typ.static_type_index.load(Ordering::Relaxed);
        debug_assert!(index != 0);
        let i = (index - 1) as usize;
        let mut table = managed_static_runtime().types.lock();
        if table.len() <= i {
            table.resize_with(i + 1, ManagedStaticRecord::default);
        }
        if let Some(existing) = table[i].typ {
            debug_assert!(
                core::ptr::eq(existing, typ),
                "managed static type index reused"
            );
        }
        table[i].typ = Some(typ);
    }

    #[cfg(test)]
    pub(crate) fn for_each_managed_static(f: impl FnMut(&'static Py<Self>)) {
        let table = managed_static_runtime().types.lock();
        table.iter().filter_map(|record| record.typ).for_each(f);
    }

    // Entries are exact, callback-free weakrefs; checking death must not
    // upgrade a referent and release its last strong reference under the lock.
    fn push_subclass(subclasses: &mut Vec<PyRef<PyWeak>>, weak: PyRef<PyWeak>) {
        if subclasses.len() == subclasses.capacity() {
            subclasses.retain(|entry| !entry.is_dead());
            // Leave room for more registrations even if only one entry was dead.
            subclasses.reserve(subclasses.len() / 2 + 1);
        }
        subclasses.push(weak);
    }

    fn register_heap_subclass_of_static(index: u32, weak: PyRef<PyWeak>) {
        debug_assert!(index != 0);
        let i = (index - 1) as usize;
        let mut table = managed_static_runtime().types.lock();
        if table.len() <= i {
            table.resize_with(i + 1, ManagedStaticRecord::default);
        }
        Self::push_subclass(&mut table[i].heap_subclasses, weak);
    }

    /// Heap types: `self.subclasses`. Static types: this interpreter's list.
    pub(crate) fn subclass_list<'a>(
        &'a self,
        vm: &'a VirtualMachine,
    ) -> &'a PyRwLock<Vec<PyRef<PyWeak>>> {
        let index = self.static_type_index.load(Ordering::Relaxed);
        if index == 0 {
            &self.subclasses
        } else {
            &vm.state.types.slot(index).subclasses
        }
    }

    /// Heap types: payload `tp_dict`. Static types: this interpreter's dict.
    #[inline]
    pub(crate) fn namespace<'a>(&'a self, vm: &'a VirtualMachine) -> &'a TypeNamespace {
        let index = self.static_type_index.load(Ordering::Relaxed);
        if index == 0 {
            &self.attributes
        } else if let Some(ns) = vm.state.types.slot(index).attributes.get() {
            ns
        } else {
            self.namespace_miss(vm, index)
        }
    }

    #[cold]
    fn namespace_miss<'a>(&'a self, vm: &'a VirtualMachine, index: u32) -> &'a TypeNamespace {
        // SAFETY: a `PyType` is only ever the payload of a `Py<PyType>`.
        let typ = unsafe { &*Py::<Self>::from_payload_ptr(self) };
        Self::ensure_static_type_state(as_static_type(typ), vm);
        vm.state
            .types
            .slot(index)
            .attributes
            .get_or_init(|| TypeNamespace::Dict(vm.ctx.new_dict()))
    }

    pub(crate) fn store_static_dict_fill(
        typ: &Py<Self>,
        populate: fn(&'static Context, &'static Py<Self>, &NativeOperators),
        operators: NativeOperators,
    ) {
        let typ = as_static_type(typ);
        let index = typ.static_type_index.load(Ordering::Relaxed);
        debug_assert!(index != 0);
        let i = (index - 1) as usize;
        let mut table = managed_static_runtime().types.lock();
        if table.len() <= i {
            table.resize_with(i + 1, ManagedStaticRecord::default);
        }
        table[i].populate = Some(populate);
        table[i].operators = Some(operators);
        if table[i].typ.is_none() {
            table[i].typ = Some(typ);
        }
    }

    pub(crate) fn with_subclass_list<R>(
        &self,
        f: impl FnOnce(&PyRwLock<Vec<PyRef<PyWeak>>>) -> R,
    ) -> R {
        let index = self.static_type_index.load(Ordering::Relaxed);
        if index == 0 || !crate::vm::thread::current_vm_is_set() {
            f(&self.subclasses)
        } else {
            match crate::vm::thread::try_with_current_vm(|vm| f(self.subclass_list(vm))) {
                Some(result) => result,
                // Same-thread: the current-VM check above passed.
                None => unreachable!("current VM was set"),
            }
        }
    }

    pub(crate) fn collect_subclass_types(list: &PyRwLock<Vec<PyRef<PyWeak>>>) -> Vec<PyTypeRef> {
        list.read()
            .iter()
            .filter_map(|weak| weak.upgrade())
            .filter_map(|obj| obj.downcast::<Self>().ok())
            .collect()
    }

    pub(crate) fn ensure_static_type_state(typ: &Py<Self>, vm: &VirtualMachine) {
        let index = typ.static_type_index.load(Ordering::Relaxed);
        if index == 0 {
            return;
        }
        let slot = vm.state.types.slot(index);
        if slot.ready.load(Ordering::Acquire) {
            return;
        }
        let (populate, operators) = {
            let table = managed_static_runtime().types.lock();
            let Some(record) = table.get((index - 1) as usize) else {
                return;
            };
            let Some(populate) = record.populate else {
                return;
            };
            let Some(operators) = record.operators.clone() else {
                return;
            };
            (populate, operators)
        };
        Self::with_type_lock(vm, || {
            if slot.ready.load(Ordering::Acquire) {
                return;
            }
            // Use this `vm`'s slot, not TLS: interpreter construction may
            // call us before the VM is current on the thread.
            let weak = slot.weaklist.add(
                typ.as_object(),
                super::PyWeak::static_type().to_owned(),
                true,
                false,
                None,
                None,
            );
            slot.attributes
                .get_or_init(|| TypeNamespace::Dict(vm.ctx.new_dict()));
            let ctx: &'static Context = Context::genesis();
            populate(ctx, as_static_type(typ), &operators);
            // `ready` is set only here, so this interpreter has not registered
            // `typ` on its bases yet.
            for base in typ.bases.read().as_slice() {
                Self::push_subclass(&mut base.subclass_list(vm).write(), weak.clone());
            }
            let heap_subs = {
                let mut table = managed_static_runtime().types.lock();
                table
                    .get_mut((index - 1) as usize)
                    .map_or_default(|record| {
                        record.heap_subclasses.retain(|weak| !weak.is_dead());
                        record.heap_subclasses.clone()
                    })
            };
            if !heap_subs.is_empty() {
                typ.subclass_list(vm).write().extend(heap_subs);
            }
            slot.ready.store(true, Ordering::Release);
        });
    }

    pub(crate) fn init_static_types_for_interpreter(vm: &VirtualMachine) {
        let types = {
            let table = managed_static_runtime().types.lock();
            table
                .iter()
                .filter_map(|record| record.typ)
                .collect::<Vec<_>>()
        };
        for typ in types {
            Self::ensure_static_type_state(typ, vm);
        }
    }

    /// Assign a fresh version tag. Returns 0 if the version counter has been
    /// exhausted, in which case no new cache entries can be created.
    fn assign_version_tag_inner(&self) -> u32 {
        if self.tp_versions_used.load(Ordering::Acquire) >= ATTR_CACHE_UNUSED {
            return 0;
        }
        let v = self.tp_version_tag.load(Ordering::Acquire);
        if v != 0 {
            return v;
        }

        // Assign versions to all direct bases first (MRO invariant).
        for base in self.bases.read().as_slice() {
            if base.assign_version_tag_inner() == 0 {
                return 0;
            }
        }

        loop {
            let current = NEXT_TYPE_VERSION.load(Ordering::Relaxed);
            let Some(next) = current.checked_add(1) else {
                return 0; // Overflow: version space exhausted
            };
            if NEXT_TYPE_VERSION
                .compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                self.tp_version_tag.store(current, Ordering::Release);
                return current;
            }
        }
    }

    pub(crate) fn version_for_specialization(&self, vm: &VirtualMachine) -> u32 {
        let version = self.tp_version_tag.load(Ordering::Acquire);
        if version != 0 {
            return version;
        }
        Self::with_type_lock(vm, || {
            let version = self.tp_version_tag.load(Ordering::Acquire);
            if version == 0 {
                self.assign_version_tag_inner()
            } else {
                version
            }
        })
    }

    /// Invalidate this type's version tag and cascade to all subclasses.
    fn modified_inner(&self) {
        // A heap type without a version has no subclass with one. A type that
        // interpreters share can have lost its version to another interpreter,
        // which only reached its own subclasses.
        if self.tp_version_tag.load(Ordering::Acquire) == 0
            && self.static_type_index.load(Ordering::Relaxed) == 0
        {
            return;
        }
        let subclasses = self.with_subclass_list(Self::collect_subclass_types);
        for sub in subclasses {
            sub.modified_inner();
        }
        self.tp_version_tag.store(0, Ordering::SeqCst);
        // Old cache entries are unreachable because version tags are never
        // reused. Their borrowed values use QSBR-delayed reclamation, so a
        // reader that observed the old version can still try-incref safely.
        if let Some(ext) = self.heaptype_ext.as_ref() {
            ext.specialization_cache.invalidate_for_type_modified();
        }
    }

    /// Reserve a specific tag for _testinternalcapi. Even test code must
    /// never make a stale borrowed pointer reachable by reusing a tag.
    pub(crate) fn assign_specific_version(&self, version: u32) {
        if version == 0 {
            self.modified();
            return;
        }
        let Some(next) = version.checked_add(1) else {
            return;
        };
        if NEXT_TYPE_VERSION.fetch_max(next, Ordering::Relaxed) > version {
            return;
        }
        self.tp_version_tag.store(version, Ordering::Release);
    }

    pub fn modified(&self) {
        if self.tp_version_tag.load(Ordering::Acquire) == 0 {
            return;
        }
        if let Some(()) = crate::vm::thread::try_with_current_vm(|vm| {
            Self::with_type_lock(vm, || self.modified_inner());
        }) {
            return;
        }
        self.modified_inner();
    }

    pub fn new_simple_heap(
        name: &str,
        base: &Py<Self>,
        ctx: &Context,
    ) -> Result<PyRef<Self>, String> {
        Self::new_heap(
            name,
            vec![base.to_owned()],
            Default::default(),
            Default::default(),
            Self::static_type().to_owned(),
            ctx,
        )
    }
    pub fn new_heap(
        name: &str,
        bases: Vec<PyRef<Self>>,
        attrs: PyAttributes,
        slots: PyTypeSlots,
        metaclass: PyRef<Self>,
        ctx: &Context,
    ) -> Result<PyRef<Self>, String> {
        let interpreter_id = HeapTypeExt::creating_interpreter_id();
        Self::new_named_heap(
            name,
            bases,
            attrs,
            slots,
            metaclass,
            ctx,
            interpreter_id,
            false,
        )
    }

    /// Create a heap type that every interpreter shares, for a process-wide
    /// cell. It is never freed.
    ///
    /// Like a static type it is on no GC list, and each interpreter has its own
    /// `tp_dict`, `tp_subclasses` and `tp_weaklist` for it: what one interpreter
    /// stores on the type must not be reachable from another. `attrs` is what
    /// every namespace starts with, so its values must be immutable.
    pub fn new_shared_heap(
        name: &str,
        bases: Vec<PyRef<Self>>,
        attrs: PyAttributes,
        slots: PyTypeSlots,
        metaclass: PyRef<Self>,
        ctx: &Context,
    ) -> Result<PyRef<Self>, String> {
        let mro = Self::resolve_mro(&bases)?;
        // Deferring the MRO also leaves the type out of the subclass lists of
        // its bases; `ensure_static_type_state` adds it to each interpreter's.
        let typ = Self::new_named_heap(name, bases, attrs, slots, metaclass, ctx, None, true)?;
        *typ.mro.write() = core::iter::once(typ.clone()).chain(mro).collect();
        typ.init_slots(ctx);

        typ.as_object().gc_untrack();
        typ.bases.read().as_untyped().as_object().gc_untrack();
        if let Some(dict) = typ.attributes.as_dict() {
            dict.as_object().gc_untrack();
        }
        typ.as_object().make_immortal();

        typ.static_type_index
            .store(Self::alloc_static_type_index(), Ordering::Relaxed);
        Self::register_as_managed_static(&typ);
        Self::store_static_dict_fill(
            &typ,
            |ctx, typ, _| {
                for (name, value) in typ.attributes.attributes(ctx) {
                    typ.set_attr(name, value);
                }
            },
            Default::default(),
        );
        crate::vm::thread::try_with_current_vm(|vm| {
            Self::ensure_static_type_state(&typ, vm);
        });
        Ok(typ)
    }

    #[allow(clippy::too_many_arguments)]
    fn new_named_heap(
        name: &str,
        bases: Vec<PyRef<Self>>,
        attrs: PyAttributes,
        slots: PyTypeSlots,
        metaclass: PyRef<Self>,
        ctx: &Context,
        interpreter_id: Option<i64>,
        defer_mro: bool,
    ) -> Result<PyRef<Self>, String> {
        // TODO: ensure clean slot name
        // assert_eq!(slots.name.borrow(), "");

        // Set HEAPTYPE flag for heap-allocated types
        slots.flags.insert(PyTypeFlags::HEAPTYPE);

        let name_utf8 = ctx.new_utf8_str(name);
        let name = name_utf8.clone().into_wtf8();
        let heaptype_ext = HeapTypeExt {
            name: PyRwLock::new(name_utf8),
            qualname: PyRwLock::new(name),
            slots: None,
            type_data: PyRwLock::new(None),
            c_slots: PyRwLock::new(None),
            specialization_cache: TypeSpecializationCache::new(),
            interpreter_id,
        };
        let bases = PyTuple::new_ref_typed(bases, ctx);
        let base = bases.as_slice()[0].clone();

        Self::new_heap_inner(
            base,
            bases,
            attrs,
            slots,
            heaptype_ext,
            metaclass,
            ctx,
            defer_mro,
        )
    }

    /// Equivalent to CPython's PyType_Check macro
    /// Checks if obj is an instance of type (or its subclass)
    pub(crate) fn check(obj: &PyObject) -> Option<&Py<Self>> {
        obj.downcast_ref::<Self>()
    }

    fn resolve_mro(bases: &[PyRef<Self>]) -> Result<Vec<PyTypeRef>, String> {
        // Check for duplicates in bases.
        let mut unique_bases = HashSet::new();
        for base in bases {
            if !unique_bases.insert(base.get_id()) {
                return Err(format!("duplicate base class {}", base.name()));
            }
        }

        let mut mros: Vec<_> = bases
            .iter()
            .map(|base| base.mro_map_collect(|t| t.to_owned()))
            .collect();
        if bases.len() > 1 {
            // C3 also merges the direct bases to preserve their local precedence.
            mros.push(bases.to_vec());
        }
        linearise_mro(mros)
    }

    /// Inherit SEQUENCE and MAPPING flags from base classes
    /// Check all bases in order and inherit the first SEQUENCE or MAPPING flag found
    fn inherit_patma_flags(slots: &mut PyTypeSlots, bases: &[PyRef<Self>]) {
        // If flags are already set, don't override
        if !slots.flags.load().is_disjoint(&PyTypeFlags::COLLECTION) {
            return;
        }

        // Check each base in order and inherit the first collection flag found
        for base in bases {
            let base_flags = base.slots.flags.load() & PyTypeFlags::COLLECTION;
            if !base_flags.is_empty() {
                slots.flags |= base_flags;
                return;
            }
        }
    }

    fn inherit_subclass_flags(slots: &mut PyTypeSlots, bases: &[PyRef<Self>]) {
        let mut inherited = PyTypeFlags::empty();
        for base in bases {
            inherited |= base.slots.flags.load() & PyTypeFlags::SUBCLASS_FLAGS;
        }
        slots.flags |= inherited;
    }

    fn compute_subclass_flags(&self, ctx: &Context) -> PyTypeFlags {
        let is_subclass = |base: &Py<Self>| self.mro.read().iter().any(|cls| cls.is(base));
        let mut flags = PyTypeFlags::empty();
        if is_subclass(ctx.types.int_type) {
            flags.insert(PyTypeFlags::LONG_SUBCLASS);
        }
        if is_subclass(ctx.types.list_type) {
            flags.insert(PyTypeFlags::LIST_SUBCLASS);
        }
        if is_subclass(ctx.types.tuple_type) {
            flags.insert(PyTypeFlags::TUPLE_SUBCLASS);
        }
        if is_subclass(ctx.types.bytes_type) {
            flags.insert(PyTypeFlags::BYTES_SUBCLASS);
        }
        if is_subclass(ctx.types.str_type) {
            flags.insert(PyTypeFlags::UNICODE_SUBCLASS);
        }
        if is_subclass(ctx.types.dict_type) {
            flags.insert(PyTypeFlags::DICT_SUBCLASS);
        }
        if is_subclass(ctx.exceptions.base_exception_type) {
            flags.insert(PyTypeFlags::BASE_EXC_SUBCLASS);
        }
        if is_subclass(ctx.types.type_type) {
            flags.insert(PyTypeFlags::TYPE_SUBCLASS);
        }
        flags
    }

    fn update_subclass_flags_recursive(&self, ctx: &Context) {
        self.slots.flags.replace_masked(
            PyTypeFlags::SUBCLASS_FLAGS,
            self.compute_subclass_flags(ctx),
        );
        for subclass in self.with_subclass_list(Self::collect_subclass_types) {
            subclass.update_subclass_flags_recursive(ctx);
        }
    }

    pub fn has_patma_collection_flag(&self, flag: u8) -> bool {
        debug_assert!(flag == PyTypeFlags::SEQUENCE || flag == PyTypeFlags::MAPPING);
        self.slots.flags.has_feature(flag)
    }

    pub fn set_is_abstract(&self, is_abstract: bool) {
        if is_abstract {
            self.slots.flags.insert(PyTypeFlags::IS_ABSTRACT);
        } else {
            self.slots.flags.remove(PyTypeFlags::IS_ABSTRACT);
        }
        self.modified();
    }

    pub fn set_abc_collection_flags_recursive(&self, flags: PyTypeFlags) {
        let flags = flags & PyTypeFlags::COLLECTION;
        if flags.is_empty() {
            return;
        }
        self.slots
            .flags
            .replace_masked(PyTypeFlags::COLLECTION, flags);
        self.modified();
        for subclass in self.with_subclass_list(Self::collect_subclass_types) {
            subclass.set_abc_collection_flags_recursive(flags);
        }
    }

    /// Check for __abc_tpflags__ and set the appropriate flags
    /// This checks in attrs and all base classes for __abc_tpflags__
    fn check_abc_tpflags(
        slots: &mut PyTypeSlots,
        attrs: &PyAttributes,
        bases: &[PyRef<Self>],
        ctx: &Context,
    ) -> Result<(), String> {
        // Always validate this class's own __abc_tpflags__ even when slot
        // flags were already inherited, otherwise a child setting both
        // Py_TPFLAGS_SEQUENCE and Py_TPFLAGS_MAPPING would slip through.
        let abc_tpflags_name = ctx.intern_str("__abc_tpflags__");
        if let Some(abc_tpflags_obj) = attrs.get(abc_tpflags_name)
            && let Some(int_obj) = abc_tpflags_obj.downcast_ref::<crate::builtins::int::PyInt>()
        {
            let flags_val = int_obj.as_bigint().to_i64().unwrap_or(0);
            let abc_flags = PyTypeFlags::from_bits_truncate(flags_val as u64);
            let masked = abc_flags & PyTypeFlags::COLLECTION;
            if masked == PyTypeFlags::COLLECTION {
                return Err(
                    "__abc_tpflags__ cannot be both Py_TPFLAGS_SEQUENCE and Py_TPFLAGS_MAPPING"
                        .to_owned(),
                );
            }
            slots.flags.remove_masked(PyTypeFlags::COLLECTION);
            slots.flags |= masked;
            return Ok(());
        }

        // No __abc_tpflags__ on this class. Inheritance already happened in
        // inherit_patma_flags, using base order and including ABC markers.
        if !slots.flags.load().is_disjoint(&PyTypeFlags::COLLECTION) {
            return Ok(());
        }

        // Then check in base classes for legacy paths that bypassed
        // inherit_patma_flags.
        for base in bases {
            if let Some(abc_tpflags_obj) = base.find_name_in_mro(abc_tpflags_name)
                && let Some(int_obj) = abc_tpflags_obj.downcast_ref::<crate::builtins::int::PyInt>()
            {
                let flags_val = int_obj.as_bigint().to_i64().unwrap_or(0);
                let abc_flags = PyTypeFlags::from_bits_truncate(flags_val as u64);
                let masked = abc_flags & PyTypeFlags::COLLECTION;
                if masked == PyTypeFlags::COLLECTION {
                    return Err(
                        "__abc_tpflags__ cannot be both Py_TPFLAGS_SEQUENCE and Py_TPFLAGS_MAPPING"
                            .to_owned(),
                    );
                }
                slots.flags.remove_masked(PyTypeFlags::COLLECTION);
                slots.flags |= masked;
                return Ok(());
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn new_heap_inner(
        base: PyRef<Self>,
        bases: PyTypeTupleRef,
        attrs: PyAttributes,
        mut slots: PyTypeSlots,
        heaptype_ext: HeapTypeExt,
        metaclass: PyRef<Self>,
        ctx: &Context,
        defer_mro: bool,
    ) -> Result<PyRef<Self>, String> {
        let mro = if defer_mro {
            // Leave tp_mro unset so a custom metaclass mro() sees __mro__ is None.
            Vec::new()
        } else {
            Self::resolve_mro(bases.as_slice())?
        };

        // Layout flags come from each direct base's own flags. A custom
        // mro() can omit a physical base from the stored MRO.
        if bases
            .as_slice()
            .iter()
            .any(|b| b.slots.flags.has_feature(PyTypeFlags::HAS_DICT))
        {
            slots.flags.insert(PyTypeFlags::HAS_DICT);
        }
        if bases
            .as_slice()
            .iter()
            .any(|b| b.slots.flags.has_feature(PyTypeFlags::MANAGED_DICT))
        {
            slots.flags.insert(PyTypeFlags::MANAGED_DICT);
        }

        if bases
            .as_slice()
            .iter()
            .any(|b| b.slots.flags.has_feature(PyTypeFlags::HAS_WEAKREF))
        {
            slots.flags |= WEAKREF_FLAGS;
        }

        Self::inherit_subclass_flags(&mut slots, bases.as_slice());

        // Inherit SEQUENCE and MAPPING flags from base classes
        Self::inherit_patma_flags(&mut slots, bases.as_slice());

        // Check for __abc_tpflags__ from ABCMeta (for collections.abc.Sequence, Mapping, etc.)
        Self::check_abc_tpflags(&mut slots, &attrs, bases.as_slice(), ctx)?;

        if slots.basicsize == 0 {
            slots.basicsize = base.slots.basicsize;
        }

        // Normalize: any type with HAS_WEAKREF gets MANAGED_WEAKREF
        if slots.flags.has_feature(PyTypeFlags::HAS_WEAKREF) {
            slots.flags.insert(PyTypeFlags::MANAGED_WEAKREF);
        }

        if let Some(qualname) = attrs.get(identifier!(ctx, __qualname__))
            && !qualname.fast_isinstance(ctx.types.str_type)
        {
            return Err(format!(
                "type __qualname__ must be a str, not {}",
                qualname.class().name()
            ));
        }

        Self::check_metaclass_payload(&metaclass, ctx.types.type_type)?;
        let payload = Self {
            base: Some(base).into(),
            bases: PyRwLock::new(bases),
            mro: PyRwLock::new(mro),
            subclasses: PyRwLock::default(),
            attributes: TypeNamespace::new(attrs, ctx),
            slots,
            heaptype_ext: Some(Pin::new(Box::new(heaptype_ext))),
            static_type_index: AtomicU32::new(0),
            tp_version_tag: AtomicU32::new(0),
            tp_versions_used: AtomicU16::new(0),
        };
        // SAFETY: just checked that metaclass adds no native payload to type.
        let new_type = unsafe { PyRef::new_ref(payload, metaclass, None) };
        if !defer_mro {
            new_type.mro.write().insert(0, new_type.clone());
            new_type.init_slots(ctx);

            let weakref_type = super::PyWeak::static_type();
            for base in new_type.bases.read().as_slice() {
                let weak = new_type
                    .as_object()
                    .downgrade_with_weakref_typ_opt(None, weakref_type.to_owned())
                    .unwrap();
                if crate::vm::thread::try_with_current_vm(|vm| {
                    Self::push_subclass(&mut base.subclass_list(vm).write(), weak.clone());
                })
                .is_some()
                {
                    continue;
                }
                // No interpreter yet: heap-to-heap links stay on the type.
                // Heap-to-static links go on the process-wide table so each
                // interpreter attaches them in `ensure_static_type_state`.
                let index = base.static_type_index.load(Ordering::Relaxed);
                if index == 0 {
                    Self::push_subclass(&mut base.subclasses.write(), weak);
                } else {
                    Self::register_heap_subclass_of_static(index, weak);
                }
            }
        }

        Ok(new_type)
    }

    pub fn new_static(
        base: PyRef<Self>,
        attrs: PyAttributes,
        mut slots: PyTypeSlots,
        metaclass: PyRef<Self>,
    ) -> Result<PyRef<Self>, String> {
        if base.slots.flags.has_feature(PyTypeFlags::HAS_DICT) {
            slots.flags.insert(PyTypeFlags::HAS_DICT);
        }
        if base.slots.flags.has_feature(PyTypeFlags::HAS_WEAKREF) {
            slots.flags |= WEAKREF_FLAGS;
        }

        // Inherit SEQUENCE and MAPPING flags from base class
        // For static types, we only have a single base
        Self::inherit_patma_flags(&mut slots, core::slice::from_ref(&base));
        Self::inherit_subclass_flags(&mut slots, core::slice::from_ref(&base));

        if slots.basicsize == 0 {
            slots.basicsize = base.slots.basicsize;
        }

        // Normalize: any type with HAS_WEAKREF gets MANAGED_WEAKREF
        if slots.flags.has_feature(PyTypeFlags::HAS_WEAKREF) {
            slots.flags.insert(PyTypeFlags::MANAGED_WEAKREF);
        }

        Self::check_metaclass_payload(&metaclass, Self::static_type())?;
        let bases =
            PyTuple::new_ref_typed_untracked(vec![base.clone()], PyTuple::static_type().to_owned());
        let mro = base.mro_map_collect(|x| x.to_owned());

        let payload = Self {
            base: Some(base).into(),
            bases: PyRwLock::new(bases),
            mro: PyRwLock::new(mro),
            subclasses: PyRwLock::default(),
            attributes: attrs.into(),
            slots,
            heaptype_ext: None,
            static_type_index: AtomicU32::new(Self::alloc_static_type_index()),
            tp_version_tag: AtomicU32::new(0),
            tp_versions_used: AtomicU16::new(0),
        };
        // Static types, those that stand for a type from PyType_FromSpec too,
        // and every `bases` tuple built here are shared by all interpreters, so
        // they are not collection candidates for any of them.
        // SAFETY: checked above that metaclass adds no native payload to type.
        let new_type = unsafe { PyRef::new_ref_untracked(payload, metaclass, None) };

        new_type.mro.write().insert(0, new_type.clone());

        // Note: inherit_slots is called in PyClassImpl::init_class after
        // slots are fully initialized by make_slots()

        Self::set_new(&new_type.slots, new_type.base.deref(), false);
        Self::set_alloc(&new_type.slots, new_type.base.deref());

        Self::register_as_managed_static(&new_type);
        crate::vm::thread::try_with_current_vm(|vm| {
            Self::ensure_static_type_state(&new_type, vm);
        });

        Ok(new_type)
    }

    pub(crate) fn init_slots(&self, ctx: &Context) {
        // Inherit slots from MRO (mro[0] is self, so skip it)
        let mro_guard = self.mro.read();
        if mro_guard.is_empty() {
            return;
        }
        let mro: Vec<_> = mro_guard[1..].to_vec();
        drop(mro_guard);
        for base in &mro {
            self.inherit_slots(base);
        }

        // Wire dunder methods to slots
        #[allow(clippy::mutable_key_type)]
        let mut slot_name_set = std::collections::HashSet::new();

        let collect_names = |cls: &Self, set: &mut std::collections::HashSet<_>| {
            let names =
                crate::vm::thread::try_with_current_vm(|vm| cls.namespace(vm).interned_names(ctx))
                    .unwrap_or_else(|| cls.attributes.interned_names(ctx));
            for name in names {
                if name.as_bytes().starts_with(b"__") && name.as_bytes().ends_with(b"__") {
                    set.insert(name);
                }
            }
        };

        // mro[0] is self, so skip it; self.attributes is checked separately below
        for cls in &self.mro.read()[1..] {
            collect_names(cls, &mut slot_name_set);
        }
        collect_names(self, &mut slot_name_set);
        // Sort for deterministic iteration order (important for slot processing)
        let mut slot_names: Vec<_> = slot_name_set.into_iter().collect();
        slot_names.sort_by_key(|name| name.as_str());
        for attr_name in slot_names {
            crate::vm::thread::try_with_current_vm(|vm| {
                self.update_slot::<true>(attr_name, vm);
            });
        }

        Self::set_new(&self.slots, self.base.deref(), true);
        Self::set_alloc(&self.slots, self.base.deref());
    }

    /// Recompute every slot for this type and all its descendants. update_all_slots
    ///
    /// Unlike `init_slots`, which is additive and driven only by the dunder names
    /// present in the current MRO, this iterates the full `SLOT_DEFS` name table so
    /// a slot whose method left the MRO is reset instead of left stale. Must be
    /// called under the type lock after MROs have been recomputed.
    pub(crate) fn update_all_slots(&self, vm: &VirtualMachine) {
        // Invalidate version tags first; cascades to subclasses.
        self.modified_inner();
        // Distinct names only; update_slot fans out to every SLOT_DEFS entry
        // sharing the name and recurses into subclasses on its own.
        let mut seen = std::collections::HashSet::new();
        for def in SLOT_DEFS {
            if seen.insert(def.name) {
                let name = vm.ctx.intern_str(def.name);
                self.update_slot::<true>(name, vm);
            }
        }
    }

    /// type_ready_set_new: a static type with no tp_new whose base is object
    /// gets DISALLOW_INSTANTIATION and keeps tp_new unset. Heap types inherit
    /// the base's tp_new. The inherited function allocates through tp_alloc if
    /// it follows CPython, and the base payload otherwise, so a static type that
    /// inherits a non-NULL tp_new must set its own tp_alloc or have the same
    /// basicsize as that base. Heap types, including native types flagged
    /// HEAPTYPE, reuse the base payload like classes created at runtime.
    fn set_new(slots: &PyTypeSlots, base: Option<&Py<Self>>, heap: bool) {
        let is_heap = heap || slots.flags.has_feature(PyTypeFlags::HEAPTYPE);

        if !is_heap
            && slots.new.load().is_none()
            && base.is_some_and(|b| core::ptr::eq(b, object::PyBaseObject::static_type()))
        {
            slots.flags.insert(PyTypeFlags::DISALLOW_INSTANTIATION);
        }

        if slots.flags.has_feature(PyTypeFlags::DISALLOW_INSTANTIATION) {
            slots.new.store(None);
            slots.c_slots.store(None);
        } else if slots.new.load().is_none() {
            let inherited = base.and_then(|base| base.slots.new.load());
            if !is_heap
                && slots.alloc.load().is_none()
                && inherited.is_some()
                && let Some(base) = base
                && slots.basicsize != base.slots.basicsize
            {
                panic!(
                    "static type '{}' inherits tp_new from '{}' but basicsize {} != {}; \
                     the inherited tp_new allocates the base payload",
                    slots.name, base.slots.name, slots.basicsize, base.slots.basicsize
                );
            }
            slots.new.store(inherited);
            slots
                .c_slots
                .store(base.and_then(|base| base.slots.c_slots.load()));
        }
    }

    /// Type objects always have a `PyType` payload, so the metaclass must not
    /// promise a larger one.
    fn check_metaclass_payload(metaclass: &Py<Self>, type_type: &Py<Self>) -> Result<(), String> {
        if metaclass.fast_issubclass(type_type)
            && metaclass.slots.basicsize == type_type.slots.basicsize
        {
            Ok(())
        } else {
            Err(format!(
                "metaclass '{}' does not have the instance layout of 'type'",
                metaclass.name()
            ))
        }
    }

    fn set_alloc(slots: &PyTypeSlots, base: Option<&Py<Self>>) {
        if slots.alloc.load().is_none() {
            slots
                .alloc
                .store(base.and_then(|base| base.slots.alloc.load()));
        }
    }

    pub(crate) fn finalize_bootstrap_static(typ: &Py<Self>) {
        Self::set_new(&typ.slots, typ.base.deref(), false);
        Self::set_alloc(&typ.slots, typ.base.deref());
    }

    /// Inherit slots from base type. inherit_slots
    pub(crate) fn inherit_slots(&self, base: &Self) {
        // Use SLOT_DEFS to iterate all slots
        for def in SLOT_DEFS {
            def.accessor.copyslot_if_none(self, base);
        }
    }

    // This is used for class initialization where the vm is not yet available.
    pub fn set_str_attr<V: Into<PyObjectRef>>(
        &self,
        attr_name: &str,
        value: V,
        ctx: impl AsRef<Context>,
    ) {
        let ctx = ctx.as_ref();
        let attr_name = ctx.intern_str(attr_name);
        self.set_attr(attr_name, value.into())
    }

    pub fn set_attr(&self, attr_name: &'static PyStrInterned, value: PyObjectRef) {
        // Invalidate the version before releasing the old attribute.
        self.modified();
        let index = self.static_type_index.load(Ordering::Relaxed);
        if index == 0 {
            self.attributes.set(attr_name, value);
            return;
        }
        if crate::vm::thread::try_with_current_vm(|vm| {
            self.namespace(vm).set(attr_name, value);
        })
        .is_none()
        {
            debug_assert!(false, "static type dict write without a running VM");
        }
    }

    /// Internal get_attr implementation for fast lookup on a class.
    /// Searches the full MRO (including self) with method cache acceleration.
    pub fn get_attr(&self, attr_name: &'static PyStrInterned) -> Option<PyObjectRef> {
        self.find_name_in_mro(attr_name)
    }

    /// `_PyType_LookupRefAndVersion` equivalent for interned names.
    /// Returns the observed lookup result and the type version used for the lookup.
    ///
    /// Uses a lock-free SeqLock-style pattern:
    ///   Read:  load sequence/version/name → load value + try_to_owned →
    ///          validate value pointer + sequence
    ///   Write: sequence(begin) → version=0 → swap value/name → version=assigned → sequence(end)
    pub(crate) fn lookup_ref_and_version_interned(
        &self,
        name: &'static PyStrInterned,
        vm: &VirtualMachine,
    ) -> (Option<PyObjectRef>, u32) {
        #[cfg(all(feature = "threading", debug_assertions))]
        crate::vm::thread::debug_assert_current_thread_attached();

        let cache = &vm.state.types.cache;
        let version = self.tp_version_tag.load(Ordering::Acquire);
        if version != 0 {
            let idx = type_cache_hash(version, name);
            let entry = &cache.entries[idx];
            let name_ptr = name as *const _ as *mut _;
            loop {
                let seq1 = entry.begin_read();
                let Some(entry_version) = entry.matching_version(&self.tp_version_tag) else {
                    break;
                };
                if !core::ptr::eq(entry.name.load(Ordering::Relaxed), name_ptr) {
                    break;
                }
                let ptr = entry.value.load(Ordering::Acquire);
                if ptr.is_null() {
                    if entry.end_read(seq1) {
                        return (None, entry_version);
                    }
                    continue;
                }
                if let Some(cloned) = unsafe { PyObject::try_to_owned_from_ptr(ptr) } {
                    let same_ptr = core::ptr::eq(entry.value.load(Ordering::Relaxed), ptr);
                    if same_ptr && entry.end_read(seq1) {
                        return (Some(cloned), entry_version);
                    }
                    continue;
                }
                break;
            }
        }

        Self::with_type_lock(vm, || {
            let assigned = if self.tp_version_tag.load(Ordering::Acquire) == 0 {
                self.assign_version_tag_inner()
            } else {
                self.tp_version_tag.load(Ordering::Acquire)
            };
            let result = self.find_name_in_mro_uncached(name, vm);
            if assigned != 0
                && !cache.clearing.load(Ordering::Acquire)
                && self.tp_version_tag.load(Ordering::Acquire) == assigned
            {
                let idx = type_cache_hash(assigned, name);
                let entry = &cache.entries[idx];
                let name_ptr = name as *const _ as *mut _;
                entry.begin_write();
                entry.version.store(0, Ordering::Release);
                let new_ptr = result.as_ref().map_or(core::ptr::null_mut(), |found| {
                    // Defer memory reclamation of cached values via QSBR so
                    // racing readers never try-incref freed memory.
                    found.mark_cache_published();
                    &**found as *const PyObject as *mut _
                });
                entry.value.store(new_ptr, Ordering::Relaxed);
                entry.name.store(name_ptr, Ordering::Relaxed);
                entry.version.store(assigned, Ordering::Release);
                entry.end_write();
            }
            (result, assigned)
        })
    }

    /// Interpreters that share a type also share its `__name__` and
    /// `__qualname__`, which then cannot be instances of a class of one of them.
    fn name_to_store(&self, name: PyStrRef, vm: &VirtualMachine) -> PyStrRef {
        if self.static_type_index.load(Ordering::Relaxed) == 0
            || name.class().is(vm.ctx.types.str_type)
        {
            name
        } else {
            vm.ctx.new_str(name.as_wtf8())
        }
    }

    /// Where to cache functions for specialization. A type that interpreters
    /// share has no such place: the functions belong to one of them.
    fn specialization_ext(&self) -> Option<&HeapTypeExt> {
        (self.static_type_index.load(Ordering::Relaxed) == 0)
            .then_some(self.heaptype_ext.as_deref())?
    }

    /// Cache __init__ for CALL_ALLOC_AND_ENTER_INIT specialization.
    /// The cache is valid only when guarded by the type version check.
    pub(crate) fn cache_init_for_specialization(
        &self,
        init: PyRef<PyFunction>,
        tp_version: u32,
        vm: &VirtualMachine,
    ) -> bool {
        let Some(ext) = self.specialization_ext() else {
            return false;
        };
        if tp_version == 0 {
            return false;
        }
        Self::with_type_lock(vm, || {
            if self.tp_version_tag.load(Ordering::Acquire) != tp_version {
                return false;
            }
            let func_version = init.get_version_for_current_state();
            if func_version == 0 {
                return false;
            }
            ext.specialization_cache.swap_init(Some(init));
            ext.specialization_cache
                .init_version
                .store(func_version, Ordering::Release);
            true
        })
    }

    /// Read cached __init__ for CALL_ALLOC_AND_ENTER_INIT specialization.
    pub(crate) fn get_cached_init_for_specialization(
        &self,
        tp_version: u32,
    ) -> Option<(PyRef<PyFunction>, u32)> {
        let ext = self.heaptype_ext.as_ref()?;
        if tp_version == 0 {
            return None;
        }
        if self.tp_version_tag.load(Ordering::Acquire) != tp_version {
            return None;
        }
        // Check order: pointer (Acquire) then function version.
        let init = ext.specialization_cache.init.load_owned()?;
        let cached_version = ext
            .specialization_cache
            .init_version
            .load(Ordering::Acquire);
        if cached_version == 0 {
            return None;
        }
        Some((init, cached_version))
    }

    /// Cache __getitem__ for BINARY_OP_SUBSCR_GETITEM specialization.
    /// The cache is valid only when guarded by the type version check.
    pub(crate) fn cache_getitem_for_specialization(
        &self,
        getitem: PyRef<PyFunction>,
        tp_version: u32,
        vm: &VirtualMachine,
    ) -> bool {
        let Some(ext) = self.specialization_ext() else {
            return false;
        };
        if tp_version == 0 {
            return false;
        }
        Self::with_type_lock(vm, || {
            if self.tp_version_tag.load(Ordering::Acquire) != tp_version {
                return false;
            }
            let func_version = getitem.get_version_for_current_state();
            if func_version == 0 {
                return false;
            }
            ext.specialization_cache.swap_getitem(Some(getitem));
            ext.specialization_cache
                .getitem_version
                .store(func_version, Ordering::Release);
            true
        })
    }

    /// Read cached __getitem__ for BINARY_OP_SUBSCR_GETITEM specialization.
    pub(crate) fn get_cached_getitem_for_specialization(&self) -> Option<(PyRef<PyFunction>, u32)> {
        let ext = self.heaptype_ext.as_ref()?;
        // Check order: pointer (Acquire) then function version.
        let getitem = ext.specialization_cache.getitem.load_owned()?;
        let cached_version = ext
            .specialization_cache
            .getitem_version
            .load(Ordering::Acquire);
        if cached_version == 0 {
            return None;
        }
        Some((getitem, cached_version))
    }

    pub fn get_direct_attr(
        &self,
        attr_name: &'static PyStrInterned,
        vm: &VirtualMachine,
    ) -> Option<PyObjectRef> {
        self.namespace(vm).get(attr_name)
    }

    /// find_name_in_mro with method cache (MCACHE).
    /// Looks in tp_dict of types in MRO, bypasses descriptors.
    fn find_name_in_mro(&self, name: &'static PyStrInterned) -> Option<PyObjectRef> {
        crate::vm::thread::try_with_current_vm(|vm| {
            self.lookup_ref_and_version_interned(name, vm).0
        })
        // No current VM: this thread is not registered for QSBR, so the
        // lock-free cache read protocol is not sound here. Walk the MRO
        // under the attributes locks instead (the dicts hold strong refs).
        .unwrap_or_else(|| self.find_name_in_mro_payload(name))
    }

    /// Raw MRO walk without cache.
    fn find_name_in_mro_uncached(
        &self,
        name: &'static PyStrInterned,
        vm: &VirtualMachine,
    ) -> Option<PyObjectRef> {
        // Keep a strong snapshot of the MRO because tp_mro can be replaced
        // during dict lookup, e.g. when comparing to non-string keys.
        let mro: Vec<PyTypeRef> = self.mro.read().iter().cloned().collect();
        for cls in &mro {
            if let Some(value) = cls.namespace(vm).get(name) {
                return Some(value);
            }
        }
        None
    }

    fn find_name_in_mro_payload(&self, name: &'static PyStrInterned) -> Option<PyObjectRef> {
        let mro: Vec<PyTypeRef> = self.mro.read().iter().cloned().collect();
        for cls in &mro {
            if cls.static_type_index.load(Ordering::Relaxed) != 0 {
                continue;
            }
            if let Some(value) = cls.attributes.get(name) {
                return Some(value);
            }
        }
        None
    }

    /// _PyType_LookupRef: look up a name through the MRO without setting an exception.
    pub fn lookup_ref(&self, name: &Py<PyStr>, vm: &VirtualMachine) -> Option<PyObjectRef> {
        let interned_name = vm.ctx.interned_str(name)?;
        self.lookup_ref_and_version_interned(interned_name, vm).0
    }

    pub fn get_super_attr(
        &self,
        attr_name: &'static PyStrInterned,
        vm: &VirtualMachine,
    ) -> Option<PyObjectRef> {
        let mro = self.mro.read();
        mro.get(1..)?
            .iter()
            .find_map(|class| class.namespace(vm).get(attr_name))
    }

    /// Fast lookup for attribute existence on a class.
    pub fn has_attr(&self, attr_name: &'static PyStrInterned) -> bool {
        self.has_name_in_mro(attr_name)
    }

    /// Check if attribute exists in MRO, using method cache for fast check.
    /// Unlike find_name_in_mro, avoids cloning the value on cache hit.
    fn has_name_in_mro(&self, name: &'static PyStrInterned) -> bool {
        crate::vm::thread::try_with_current_vm(|vm| {
            #[cfg(all(feature = "threading", debug_assertions))]
            crate::vm::thread::debug_assert_current_thread_attached();

            let version = self.tp_version_tag.load(Ordering::Acquire);
            if version != 0 {
                let idx = type_cache_hash(version, name);
                let entry = &vm.state.types.cache.entries[idx];
                let name_ptr = name as *const _ as *mut _;
                loop {
                    let seq1 = entry.begin_read();
                    if entry.matching_version(&self.tp_version_tag).is_none()
                        || !core::ptr::eq(entry.name.load(Ordering::Relaxed), name_ptr)
                    {
                        break;
                    }
                    let ptr = entry.value.load(Ordering::Acquire);
                    if entry.end_read(seq1) {
                        if !ptr.is_null() {
                            return Some(true);
                        }
                        break;
                    }
                    continue;
                }
            }

            None
        })
        .flatten()
        .unwrap_or_else(|| self.find_name_in_mro(name).is_some())
    }

    pub fn get_attributes(&self, vm: &VirtualMachine) -> PyAttributes {
        // Gather all members here:
        let mut attributes = PyAttributes::default();

        // mro[0] is self, so we iterate through the entire MRO in reverse
        for bc in self.mro.read().iter().map(|cls| -> &Self { cls }).rev() {
            attributes.extend(bc.namespace(vm).attributes(&vm.ctx));
        }

        attributes
    }

    /// Give this type a C tp_new, taking ownership of the table it is read
    /// from and installing the trampoline that reaches it.
    ///
    /// Errors if `self` is not a heap type, which is the only kind that can own
    /// a table, or if it already owns one.
    pub fn set_c_slots(&self, c_slots: CSlots, vm: &VirtualMachine) -> PyResult<()> {
        let ext = self.heaptype_ext.as_ref().ok_or_else(|| {
            vm.new_type_error(format!(
                "cannot set C slots on static type '{}'",
                self.name()
            ))
        })?;
        let mut owned = ext.c_slots.write();
        if owned.is_some() {
            return Err(vm.new_type_error(format!("type '{}' already has C slots", self.name())));
        }
        let has_new = c_slots.new.load().is_some();
        let table = OwnedCSlots::new(c_slots);
        self.slots.c_slots.store(Some(table.as_ptr()));
        if has_new {
            self.slots.new.store(Some(crate::types::c_new_trampoline));
        }
        *owned = Some(table);
        Ok(())
    }

    // bound method for every type
    pub fn __new__(zelf: PyRef<Self>, args: FuncArgs, vm: &VirtualMachine) -> PyResult {
        let (subtype, args): (PyRef<Self>, FuncArgs) = args.bind(vm)?;
        if !subtype.fast_issubclass(&zelf) {
            return Err(vm.new_type_error(format!(
                "{zelf}.__new__({subtype}): {subtype} is not a subtype of {zelf}",
                zelf = zelf.name(),
                subtype = subtype.name(),
            )));
        }
        call_slot_new(&zelf, subtype, args, vm)
    }

    fn name_inner<'a, R: 'a>(
        &'a self,
        static_f: impl FnOnce(&'static str) -> R,
        heap_f: impl FnOnce(&'a HeapTypeExt) -> R,
    ) -> R {
        if let Some(ref ext) = self.heaptype_ext {
            heap_f(ext)
        } else {
            static_f(self.slots.name)
        }
    }

    pub fn slot_name(&self) -> BorrowedValue<'_, str> {
        self.name_inner(
            |name| name.into(),
            |ext| PyRwLockReadGuard::map(ext.name.read(), |name| name.as_str()).into(),
        )
    }

    pub fn __qualname__(&self, vm: &VirtualMachine) -> PyObjectRef {
        if let Some(ref heap_type) = self.heaptype_ext {
            heap_type.qualname.read().clone().into()
        } else {
            // For static types, return the name
            vm.ctx.new_str(self.name().deref()).into()
        }
    }
    pub fn __module__(&self, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
        // Heap types store the module in the type dict. Static types take the
        // text before the last `.` of the type name, or `builtins`.
        if self.slots.flags.has_feature(PyTypeFlags::HEAPTYPE) {
            return self
                .namespace(vm)
                .get(identifier!(vm, __module__))
                .ok_or_else(|| vm.new_attribute_error("__module__"));
        }
        let slot_name = self.slot_name();
        let module = if let Some((module, _)) = slot_name.rsplit_once('.') {
            vm.ctx.intern_str(module)
        } else {
            vm.ctx.intern_str("builtins")
        };
        Ok(module.to_object())
    }

    /// The type's fully qualified name, the way the `%T` format code prints it:
    /// `module.qualname`, with a `builtins` or `__main__` module left off.
    pub fn fully_qualified_name(&self, vm: &VirtualMachine) -> PyResult<Wtf8Buf> {
        // Static types use tp_name verbatim, including its module prefix.
        if !self.slots.flags.has_feature(PyTypeFlags::HEAPTYPE) {
            return Ok((&*self.slot_name()).into());
        }
        // Read the stored metadata, bypassing metaclass and str-subclass hooks.
        // A Python name can contain lone surrogates, so neither this helper nor
        // its callers may pass it through Rust's UTF-8 Display formatting.
        let qualname = self.__qualname__(vm);
        let qualname = qualname
            .downcast_ref::<PyStr>()
            .expect("type qualname is a string")
            .as_wtf8();
        let module = self.__module__(vm)?;
        match module.downcast_ref::<PyStr>() {
            Some(module) if !matches!(module.to_str(), Some("builtins" | "__main__")) => {
                Ok(wtf8_concat!(module.as_wtf8(), '.', qualname))
            }
            _ => Ok(qualname.to_owned()),
        }
    }

    pub fn name(&self) -> BorrowedValue<'_, str> {
        self.name_inner(
            |name| name.rsplit_once('.').map_or(name, |(_, name)| name).into(),
            |ext| PyRwLockReadGuard::map(ext.name.read(), |name| name.as_str()).into(),
        )
    }

    // Type Data Slot API - CPython's PyObject_GetTypeData equivalent

    /// Initialize type data for this type. Can only be called once.
    /// Returns an error if the type is not a heap type or if data is already initialized.
    pub fn init_type_data<T: Any + Send + Sync + 'static>(&self, data: T) -> Result<(), String> {
        self.init_type_data_slot(TypeDataSlot::new(data))
    }

    /// Initialize extension storage with GC traversal and clearing callbacks.
    pub fn init_traced_type_data<T: Any + Send + Sync + Traverse>(
        &self,
        data: T,
    ) -> Result<(), String> {
        self.init_type_data_slot(TypeDataSlot::new_traced(data))
    }

    fn init_type_data_slot(&self, data: TypeDataSlot) -> Result<(), String> {
        let ext = self
            .heaptype_ext
            .as_ref()
            .ok_or_else(|| "Cannot set type data on non-heap types".to_string())?;

        let mut type_data = ext.type_data.write();
        if type_data.is_some() {
            return Err("Type data already initialized".to_string());
        }
        *type_data = Some(data);
        Ok(())
    }

    /// Get a read guard to the type data.
    /// Returns None if the type is not a heap type, has no data, or the data type doesn't match.
    pub fn get_type_data<T: Any + 'static>(&self) -> Option<TypeDataRef<'_, T>> {
        self.heaptype_ext
            .as_ref()
            .and_then(|ext| TypeDataRef::try_new(ext.type_data.read()))
    }

    /// Get a write guard to the type data.
    /// Returns None if the type is not a heap type, has no data, or the data type doesn't match.
    pub fn get_type_data_mut<T: Any + 'static>(&self) -> Option<TypeDataRefMut<'_, T>> {
        self.heaptype_ext
            .as_ref()
            .and_then(|ext| TypeDataRefMut::try_new(ext.type_data.write()))
    }

    /// Check if this type has type data of the given type.
    pub fn has_type_data<T: Any + 'static>(&self) -> bool {
        self.heaptype_ext.as_ref().is_some_and(|ext| {
            ext.type_data
                .read()
                .as_ref()
                .is_some_and(|slot| slot.get::<T>().is_some())
        })
    }
}

impl Py<PyType> {
    #[inline]
    pub fn slots(&self) -> &PyTypeSlots {
        &self.payload().slots
    }

    #[inline]
    pub fn attributes(&self) -> &TypeNamespace {
        &self.payload().attributes
    }

    #[inline]
    pub fn namespace<'a>(&'a self, vm: &'a VirtualMachine) -> &'a TypeNamespace {
        self.payload().namespace(vm)
    }

    #[inline]
    pub fn tp_version_tag(&self) -> &AtomicU32 {
        &self.payload().tp_version_tag
    }

    #[inline]
    pub fn heaptype_ext(&self) -> Option<&HeapTypeExt> {
        self.payload().heaptype_ext.as_deref()
    }

    pub fn is_subtype(&self, other: &Self) -> bool {
        is_subtype_with_mro(&self.mro.read(), self, other)
    }

    /// Equivalent to CPython's PyType_CheckExact macro
    /// Checks if obj is exactly a type (not a subclass)
    pub fn check_exact<'a>(obj: &'a PyObject, vm: &VirtualMachine) -> Option<&'a Self> {
        obj.downcast_ref_if_exact::<PyType>(vm)
    }

    /// Determines if `subclass` is actually a subclass of `cls`, this doesn't call __subclasscheck__,
    /// so only use this if `cls` is known to have not overridden the base __subclasscheck__ magic
    /// method.
    pub fn fast_issubclass(&self, cls: &impl Borrow<PyObject>) -> bool {
        let mro = self.mro.read();
        if mro.is_empty() {
            return self.as_object().is(cls.borrow());
        }
        mro.iter().any(|c| c.is(cls.borrow()))
    }

    pub fn mro_map_collect<F, R>(&self, f: F) -> Vec<R>
    where
        F: Fn(&Self) -> R,
    {
        self.mro.read().iter().map(|x| &**x).map(f).collect()
    }

    pub fn mro_collect(&self) -> Vec<PyRef<PyType>> {
        self.mro
            .read()
            .iter()
            .map(|x| &**x)
            .map(|x| x.to_owned())
            .collect()
    }

    pub fn iter_base_chain(&self) -> impl Iterator<Item = &Self> {
        core::iter::successors(Some(self), |cls| cls.base.deref())
    }

    pub fn extend_methods(&'static self, method_defs: &'static [PyMethodDef], ctx: &Context) {
        for method_def in method_defs {
            let method = method_def.to_proper_method(self, ctx);
            self.set_attr(ctx.intern_str(method_def.name), method);
        }
    }
}

impl PyType {
    pub fn __ror__(zelf: PyObjectRef, other: PyObjectRef, vm: &VirtualMachine) -> PyResult {
        or_(other, zelf, vm)
    }

    pub fn __or__(zelf: PyObjectRef, other: PyObjectRef, vm: &VirtualMachine) -> PyResult {
        or_(zelf, other, vm)
    }
}

impl Py<PyType> {
    fn check_set_special_type_attr(
        &self,
        name: &PyStrInterned,
        value: PySetterValue,
        vm: &VirtualMachine,
    ) -> PyResult<PyObjectRef> {
        let value = value.ok_or_else(|| {
            vm.new_type_error(format!(
                "cannot delete '{}' attribute of type '{}'",
                name,
                self.slot_name()
            ))
        })?;
        if self.slots.flags.has_feature(PyTypeFlags::IMMUTABLETYPE) {
            return Err(vm.new_type_error(format!(
                "cannot set '{}' attribute of immutable type '{}'",
                name,
                self.slot_name()
            )));
        }
        let name: &Py<PyStr> = name;
        vm.audit("object.__setattr__", || {
            (self.to_owned(), name.to_owned(), value.clone())
        })?;
        Ok(value)
    }
}

#[pyclass(
    itemsize = core::mem::size_of::<crate::builtins::descriptor::PyMemberDefLayout>(),
    with(
        Py,
        Constructor,
        Initializer,
        GetAttr,
        SetAttr,
        Callable,
        AsNumber

    ),
    flags(BASETYPE, HAS_DICT, HAS_WEAKREF, TYPE_SUBCLASS)
)]
impl PyType {
    #[pymethod]
    #[inline]
    fn __repr__(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<PyStrRef> {
        let zelf = zelf
            .downcast_ref::<Self>()
            .ok_or_else(|| vm.new_type_error("unexpected payload for __repr__"))?;
        Ok(vm.ctx.new_str(Self::repr_str(zelf, vm)))
    }
}

/// Accepts and ignores any arguments.
struct PrepareArgs;

impl FromArgs for PrepareArgs {
    // CPython accepts and ignores every argument, independent of the display signature.
    const BINDING_PARAMS: Option<&'static [Param]> = FuncArgs::BINDING_PARAMS;

    const PARAMS: Option<&'static [Param]> = Some(&[
        Param::positional_only("name"),
        Param::positional_only("bases"),
        Param::var_keyword("kwds"),
    ]);

    fn from_args(_vm: &VirtualMachine, args: &mut FuncArgs) -> Result<Self, ArgumentError> {
        core::mem::take(args);
        Ok(Self)
    }
}

impl Constructor for PyType {
    type Args = FuncArgs;

    fn slot_new(metatype: PyTypeRef, args: FuncArgs, vm: &VirtualMachine) -> PyResult {
        vm_trace!("type.__new__ {:?}", args);

        let is_type_type = metatype.is(vm.ctx.types.type_type);
        if is_type_type && args.args.len() == 1 && args.kwargs.is_empty() {
            return Ok(args.args[0].class().to_owned().into());
        }

        if args.args.len() != 3 {
            return Err(vm.new_type_error(if is_type_type {
                "type() takes 1 or 3 arguments".to_owned()
            } else {
                format!(
                    "type.__new__() takes exactly 3 arguments ({} given)",
                    args.args.len()
                )
            }));
        }

        let (name, bases, dict, kwargs): (PyStrRef, PyTupleRef, PyObjectRef, KwArgs) =
            args.clone().bind_for(vm, Self::NAME)?;
        let Some(dict) = PyAnyDict::from_object(&dict) else {
            return Err(vm.new_type_error(wtf8_concat!(
                "type.__new__() argument 3 must be dict or frozendict, not ",
                dict.class().fully_qualified_name(vm)?
            )));
        };

        let (metatype, base, bases, base_is_type) = if bases.as_slice().is_empty() {
            let base = vm.ctx.types.object_type.to_owned();
            let bases = PyTuple::new_ref_typed(vec![base.clone()], &vm.ctx);
            (metatype, base, bases, false)
        } else {
            for obj in bases.as_slice() {
                if obj.downcast_ref::<Self>().is_none() {
                    if vm
                        .get_attribute_opt(obj, identifier!(vm, __mro_entries__))?
                        .is_some()
                    {
                        return Err(vm.new_type_error(
                            "type() doesn't support MRO entry resolution; \
                             use types.new_class()",
                        ));
                    }
                    return Err(vm.new_type_error("bases must be types"));
                }
            }
            let bases = bases.try_into_typed::<Self>(vm)?;

            // Search the bases for the proper metatype to deal with this:
            let winner = calculate_meta_class(metatype.clone(), bases.as_slice(), vm)?;
            let metatype = if !winner.is(&metatype) {
                let slot_new = winner.slots.new.load().ok_or_else(|| {
                    vm.new_type_error(format!("cannot create '{}' instances", winner.slot_name()))
                })?;
                // Pass it to the winner.
                return slot_new(winner, args, vm);
            } else {
                metatype
            };

            let base = best_base(bases.as_slice(), vm)?;
            let base_is_type = base.is(vm.ctx.types.type_type);

            (metatype, base.to_owned(), bases, base_is_type)
        };

        // Copy only after resolving the metaclass: its __new__ receives the
        // original namespace. A subclass with a custom iterator (e.g.
        // OrderedDict) keeps its own mapping order in the mutable type dict.
        let dict = if let Some(dict) = dict.as_object().downcast_ref_if_exact::<PyDict>(vm) {
            dict.to_owned()
        } else {
            let copied = vm.ctx.new_dict();
            // Like dict.copy(), an empty table bypasses subclass hooks.
            if !dict.is_empty() {
                copied.merge_object(dict.to_owned().into(), vm)?;
            }
            copied
        };

        if name.as_bytes().contains(&0) {
            return Err(vm.new_value_error("type name must not contain null characters"));
        }
        let name = name.try_into_utf8(vm)?;

        let qualname = dict
            .get_item_opt(identifier!(vm, __qualname__), vm)?
            .map(|obj| downcast_qualname(obj, vm))
            .transpose()?
            .unwrap_or_else(|| {
                // If __qualname__ is not provided, we can use the name as default
                name.clone().into_wtf8()
            });

        let mut attributes = dict.to_attributes(vm, |vm| {
            crate::stdlib::_warnings::warn(
                vm.ctx.exceptions.runtime_warning,
                format!("non-string key in the __dict__ of class {name}"),
                1,
                vm,
            )
        })?;
        attributes.shift_remove(identifier!(vm, __qualname__));

        // Check __doc__ for surrogates - raises UnicodeEncodeError during type creation
        if let Some(doc) = attributes.get(identifier!(vm, __doc__))
            && let Some(doc_str) = doc.downcast_ref::<PyStr>()
        {
            doc_str.ensure_valid_utf8(vm)?;
        }

        if let Some(f) = attributes.get_mut(identifier!(vm, __init_subclass__))
            && f.class().is(vm.ctx.types.function_type)
        {
            let callable = f.clone();
            *f = PyClassMethod::from(callable.clone()).into_pyobject(vm);
            super::classmethod::functools_wraps(f, &callable, vm)?;
        }

        if let Some(f) = attributes.get_mut(identifier!(vm, __class_getitem__))
            && f.class().is(vm.ctx.types.function_type)
        {
            let callable = f.clone();
            *f = PyClassMethod::from(callable.clone()).into_pyobject(vm);
            super::classmethod::functools_wraps(f, &callable, vm)?;
        }

        if let Some(f) = attributes.get_mut(identifier!(vm, __new__))
            && f.class().is(vm.ctx.types.function_type)
        {
            let callable = f.clone();
            *f = PyStaticMethod::from(callable.clone()).into_pyobject(vm);
            super::classmethod::functools_wraps(f, &callable, vm)?;
        }

        if let Some(globals) = crate::frame::current_globals() {
            let entry = attributes.entry(identifier!(vm, __module__));
            if let Entry::Vacant(entry) = entry
                && let Some(module_name) = globals.get_item_opt(identifier!(vm, __name__), vm)?
            {
                entry.insert(module_name);
            }
        }

        if attributes.get(identifier!(vm, __eq__)).is_some()
            && attributes.get(identifier!(vm, __hash__)).is_none()
        {
            // if __eq__ exists but __hash__ doesn't, overwrite it with None so it doesn't inherit the default hash
            // https://docs.python.org/3/reference/datamodel.html#object.__hash__
            attributes.insert(identifier!(vm, __hash__), vm.ctx.none.clone().into());
        }

        let (heaptype_slots, add_dict, add_weakref): (
            Option<PyRef<PyTuple<PyStrRef>>>,
            bool,
            bool,
        ) = if let Some(x) = attributes.get(identifier!(vm, __slots__)) {
            // Check if __slots__ is bytes - not allowed
            if x.class().is(vm.ctx.types.bytes_type) {
                return Err(vm.new_type_error("__slots__ items must be strings, not 'bytes'"));
            }

            let slots = if x.class().is(vm.ctx.types.str_type) {
                let x = unsafe { x.downcast_unchecked_ref::<PyStr>() };
                PyTuple::new_ref_typed(vec![x.to_owned()], &vm.ctx)
            } else {
                let iter = x.get_iter(vm)?;
                let elements = {
                    let mut elements = Vec::new();
                    while let PyIterReturn::Return(element) = iter.next(vm)? {
                        // Check if any slot item is bytes
                        if element.class().is(vm.ctx.types.bytes_type) {
                            return Err(
                                vm.new_type_error("__slots__ items must be strings, not 'bytes'")
                            );
                        }
                        elements.push(element);
                    }
                    elements
                };
                let tuple = elements.into_pytuple(vm);
                tuple.try_into_typed(vm)?
            };

            // Validate slot names and track duplicates
            let mut seen_dict = false;
            let mut seen_weakref = false;
            for slot in slots.as_slice() {
                // Use isidentifier for validation (handles Unicode properly)
                if !slot.isidentifier() {
                    return Err(vm.new_type_error("__slots__ must be identifiers"));
                }

                let slot_name = slot.as_bytes();

                // Check for duplicate __dict__
                if slot_name == b"__dict__" {
                    if seen_dict {
                        return Err(
                            vm.new_type_error("__dict__ slot disallowed: we already got one")
                        );
                    }
                    seen_dict = true;
                }

                // Check for duplicate __weakref__
                if slot_name == b"__weakref__" {
                    if seen_weakref {
                        return Err(
                            vm.new_type_error("__weakref__ slot disallowed: we already got one")
                        );
                    }
                    seen_weakref = true;
                }

                // __qualname__ and __classcell__ are written by the compiler
                // and may share a name with a slot.
                if slot_name != b"__qualname__"
                    && slot_name != b"__classcell__"
                    && slot_name != b"__classdictcell__"
                    && attributes.contains_key(vm.ctx.intern_str(slot.as_wtf8()))
                {
                    return Err(vm.new_value_error(format!(
                        "'{}' in __slots__ conflicts with class variable",
                        slot.as_wtf8()
                    )));
                }
            }

            // Check if base class already has __dict__ - can't redefine it
            if seen_dict && base.slots.flags.has_feature(PyTypeFlags::HAS_DICT) {
                return Err(vm.new_type_error("__dict__ slot disallowed: we already got one"));
            }

            // Check if base class already has __weakref__ - can't redefine it
            if seen_weakref && base.slots.flags.has_feature(PyTypeFlags::HAS_WEAKREF) {
                return Err(vm.new_type_error("__weakref__ slot disallowed: we already got one"));
            }

            // Check if __dict__ or __weakref__ is in slots
            let dict_name = "__dict__";
            let weakref_name = "__weakref__";
            let has_dict = slots.as_slice().iter().any(|s| s.as_wtf8() == dict_name);
            let add_weakref = seen_weakref;

            // Filter out __dict__ and __weakref__ from slots
            // (they become descriptors, not member slots), then sort so
            // __class__ assignment can compare layouts by slot name.
            let mut filtered: Vec<PyStrRef> = slots
                .as_slice()
                .iter()
                .filter(|s| s.as_wtf8() != dict_name && s.as_wtf8() != weakref_name)
                .cloned()
                .collect();
            filtered.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
            // CPython 3.15 permits named slots on tuple subclasses. Our
            // member cells live in the object prefix, independently of the
            // tuple's elements. Other variable-size bases still only accept
            // the managed __dict__ and __weakref__ slots filtered above.
            if !filtered.is_empty()
                && base.slots.itemsize > 0
                && !base.fast_issubclass(vm.ctx.types.tuple_type)
            {
                return Err(vm.new_type_error(format!(
                    "arbitrary __slots__ not supported for subtype of '{}'",
                    base.name()
                )));
            }
            let filtered_slots = PyTuple::new_ref_typed(filtered, &vm.ctx);

            (Some(filtered_slots), has_dict, add_weakref)
        } else {
            (None, false, false)
        };

        // FIXME: this is a temporary fix. multi bases with multiple slots will break object
        let base_member_count = bases
            .as_slice()
            .iter()
            .map(|base| base.slots.member_count)
            .max()
            .unwrap();
        let heaptype_member_count = heaptype_slots.as_ref().map_or(0, |x| x.as_slice().len());
        let member_count: usize = base_member_count + heaptype_member_count;

        let mut flags = PyTypeFlags::HEAP_TYPE;

        // Check if we may add dict
        // We can only add a dict if the primary base class doesn't already have one
        // In CPython, this checks tp_dictoffset == 0
        let may_add_dict = !base.slots.flags.has_feature(PyTypeFlags::HAS_DICT);

        // Add HAS_DICT and MANAGED_DICT if:
        // 1. __slots__ is not defined AND base doesn't have dict, OR
        // 2. __dict__ is in __slots__
        if (heaptype_slots.is_none() && may_add_dict) || add_dict {
            // type_ready_managed_dict: fixed-size managed-dict types
            // get an inline values array after the object.
            flags |= if base.slots.itemsize == 0 {
                MANAGED_DICT_INLINE_FLAGS
            } else {
                MANAGED_DICT_FLAGS
            };
        }

        // Add HAS_WEAKREF if:
        // 1. __slots__ is not defined (automatic weakref support), OR
        // 2. __weakref__ is in __slots__
        let may_add_weakref = !base.slots.flags.has_feature(PyTypeFlags::HAS_WEAKREF);
        // Match type_new_slots/type_new_slots_bases: variable-size bases do
        // not gain automatic weakref storage, but explicit slots may inherit
        // it from a secondary base.
        let add_weakref = add_weakref
            || (may_add_weakref
                && if heaptype_slots.is_none() {
                    base.slots.itemsize == 0
                } else {
                    bases
                        .as_slice()
                        .iter()
                        .any(|base| base.slots.flags.has_feature(PyTypeFlags::HAS_WEAKREF))
                });
        if add_weakref {
            flags |= WEAKREF_FLAGS;
        }

        let (slots, heaptype_ext) = {
            let slots = PyTypeSlots {
                flags: crate::types::AtomicPyTypeFlags::from_plain(flags),
                member_count,
                itemsize: base.slots.itemsize,
                ..PyTypeSlots::heap_default()
            };
            let heaptype_ext = HeapTypeExt {
                name: PyRwLock::new(name),
                qualname: PyRwLock::new(qualname),
                slots: heaptype_slots.clone(),
                type_data: PyRwLock::new(None),
                c_slots: PyRwLock::new(None),
                specialization_cache: TypeSpecializationCache::new(),
                interpreter_id: HeapTypeExt::creating_interpreter_id(),
            };
            (slots, heaptype_ext)
        };

        let custom_mro = !metatype.is(vm.ctx.types.type_type);
        let typ = Self::new_heap_inner(
            base,
            bases,
            attributes,
            slots,
            heaptype_ext,
            metatype,
            &vm.ctx,
            custom_mro,
        )
        .map_err(|e| vm.new_type_error(e))?;

        // tp_dict keeps non-string keys so lookup can hash-compare them.
        if let Some(tp_dict) = typ.attributes.as_dict() {
            for (key, value) in &*dict {
                if key.downcast_ref::<PyStr>().is_none() {
                    tp_dict.set_item(&*key, value, vm)?;
                }
            }
        }

        // Fill __classcell__ before a custom mro() runs so methods that
        // close over __class__ can execute during type creation.
        if let Some(cell) = typ.attributes.get(identifier!(vm, __classcell__)) {
            let cell = PyCellRef::try_from_object(vm, cell.clone()).map_err(|_| {
                vm.new_type_error(format!(
                    "__classcell__ must be a nonlocal cell, not {}",
                    cell.class().name()
                ))
            })?;
            cell.set(Some(typ.clone().into()));
            typ.attributes.remove(identifier!(vm, __classcell__));
        }
        if let Some(cell) = typ.attributes.get(identifier!(vm, __classdictcell__)) {
            let cell = PyCellRef::try_from_object(vm, cell.clone()).map_err(|_| {
                vm.new_type_error(format!(
                    "__classdictcell__ must be a nonlocal cell, not {}",
                    cell.class().name()
                ))
            })?;
            let namespace = typ
                .attributes
                .as_dict()
                .expect("a type built by type.__new__ has a dict namespace");
            cell.set(Some(namespace.to_owned().into()));
            typ.attributes.remove(identifier!(vm, __classdictcell__));
        }

        if custom_mro {
            mro_internal(&typ, vm)?;
            typ.init_slots(&vm.ctx);
            typ.update_subclass_flags_recursive(&vm.ctx);
        }

        if let Some(ref slots) = heaptype_slots {
            let class_name = typ.name().to_string();
            for (offset, member) in (base_member_count..).zip(slots.as_slice().iter()) {
                // Apply name mangling for private attributes (__x -> _ClassName__x)
                let member_str = member
                    .to_str()
                    .ok_or_else(|| vm.new_type_error("__slots__ must be valid UTF-8 strings"))?;
                let mangled_name = mangle_name(&class_name, member_str);
                let member_def = PyMemberDef {
                    name: mangled_name.clone(),
                    kind: MemberKind::ObjectEx,
                    offset: crate::object::slot_member_offset(offset),
                    flags: PyMemberFlags::empty(),
                    doc: ItemDoc::NONE,
                };
                let attr_name = vm.ctx.intern_str(mangled_name.as_str());
                let member_descriptor: PyRef<PyMemberDescriptor> =
                    vm.ctx.new_pyref(PyMemberDescriptor {
                        common: PyDescriptorOwned {
                            typ: typ.clone(),
                            name: attr_name,
                            qualname: PyRwLock::new(None),
                        },
                        member: member_def,
                        access: MemberAccess::Offset,
                    });
                // __slots__ attributes always get a member descriptor
                // (this overrides any inherited attribute from MRO)
                typ.set_attr(attr_name, member_descriptor.into());
                // `init_slots` already ran in `new_heap_inner` before these member
                // descriptors existed, so a slot name shaped like a dunder (e.g. a
                // class that puts "__setitem__" in `__slots__` to store a per-instance
                // callable under a slot descriptor) was never wired into the type's C
                // slots (mp_ass_subscript and friends). Recompute the slot now that
                // the attribute is actually present on the type.
                if attr_name.as_bytes().starts_with(b"__") && attr_name.as_bytes().ends_with(b"__")
                {
                    typ.update_slot::<true>(attr_name, vm);
                }
            }
        }

        // All *classes* should have a dict. Exceptions are *instances* of
        // classes that define __slots__ and instances of built-in classes
        // (with exceptions, e.g function)
        // Also, type subclasses don't need their own __dict__ descriptor
        // since they inherit it from type

        // Share the interpreter's object-owned __dict__ descriptor.
        // Only add if:
        // 1. base is not type (type subclasses inherit __dict__ from type)
        // 2. the class has HAS_DICT flag (i.e., __slots__ was not defined or __dict__ is in __slots__)
        // 3. no base class in MRO already provides __dict__ descriptor
        if !base_is_type && typ.slots.flags.has_feature(PyTypeFlags::HAS_DICT) {
            let __dict__ = identifier!(vm, __dict__);
            let has_inherited_dict = typ
                .mro
                .read()
                .iter()
                .any(|base| base.namespace(vm).contains(__dict__));
            if !typ.attributes.contains(__dict__) && !has_inherited_dict {
                typ.attributes.set(
                    __dict__,
                    vm.state.common_type_descriptors().dict.clone().into(),
                );
            }
        }

        // Only a newly added weakref slot introduces a descriptor. Inherited
        // support (notably type subclasses) must not expose a new descriptor.
        if add_weakref {
            let __weakref__ = vm.ctx.intern_str("__weakref__");
            let has_inherited_weakref = typ
                .mro
                .read()
                .iter()
                .any(|base| base.namespace(vm).contains(__weakref__));
            if !typ.attributes.contains(__weakref__) && !has_inherited_weakref {
                typ.attributes.set(
                    __weakref__,
                    vm.state.common_type_descriptors().weakref.clone().into(),
                );
            }
        }

        // Set __doc__ to None if not already present in the type's dict
        // This matches CPython's behavior in type_dict_set_doc (typeobject.c)
        // which ensures every type has a __doc__ entry in its dict
        {
            let __doc__ = identifier!(vm, __doc__);
            if !typ.attributes.contains(__doc__) {
                typ.attributes.set(__doc__, vm.ctx.none());
            }
        }

        if custom_mro {
            // Like CPython's type_ready_publish, expose the type only after
            // its MRO and slots are initialized. A failed custom mro() may
            // leave the incomplete type alive through a user reference.
            Self::with_type_lock(vm, || {
                let weak = typ
                    .as_object()
                    .downgrade_with_weakref_typ_opt(None, super::PyWeak::static_type().to_owned())
                    .unwrap();
                for base in typ.bases.read().as_slice() {
                    let mut subclasses = base.subclass_list(vm).write();
                    // A reentrant __bases__ assignment may have registered
                    // this type already. Callback-free weakrefs are cached.
                    if !subclasses.iter().any(|existing| existing.is(&weak)) {
                        Self::push_subclass(&mut subclasses, weak.clone());
                    }
                }
            });
        }

        // avoid deadlock
        let attributes = typ
            .attributes
            .entries()
            .into_iter()
            .filter_map(|(name, obj)| {
                vm.get_method(obj.clone(), identifier!(vm, __set_name__))
                    .map(|res| res.map(|meth| (obj, name, meth)))
            })
            .collect::<PyResult<Vec<_>>>()?;
        for (obj, name, set_name) in attributes {
            let name_repr = name
                .str(vm)
                .map_or_else(|_| "?".to_owned(), |name| name.to_string());
            set_name.call((typ.clone(), name), vm).inspect_err(|e| {
                // PEP 678: Add a note to the original exception instead of wrapping it
                // (Python 3.12+, gh-77757)
                let note = format!(
                    "Error calling __set_name__ on '{}' instance '{}' in '{}'",
                    obj.class().name(),
                    name_repr,
                    typ.name()
                );
                // Ignore result - adding a note is best-effort, the original exception is what matters
                drop(vm.call_method(e.as_object(), "add_note", (vm.ctx.new_str(note.as_str()),)));
            })?;
        }

        // type_new_init_subclass: super(type, type).__init_subclass__(**kwds)
        let super_obj = vm
            .ctx
            .types
            .super_type
            .as_object()
            .call((typ.clone(), typ.clone()), vm)?;
        super_obj
            .get_attr(identifier!(vm, __init_subclass__), vm)?
            .call(kwargs, vm)?;

        Ok(typ.into())
    }

    fn py_new(_cls: &Py<PyType>, _args: Self::Args, _vm: &VirtualMachine) -> PyResult<Self> {
        unimplemented!("use slot_new")
    }
}

const SIGNATURE_END_MARKER: &str = ")\n--\n\n";
fn get_signature(doc: &str) -> Option<&str> {
    let index = doc.find(SIGNATURE_END_MARKER)?;
    // Like CPython's skip_signature, a blank paragraph ends the header search.
    if doc[..index].contains("\n\n") {
        return None;
    }
    Some(&doc[..=index])
}

fn find_signature<'a>(name: &str, doc: &'a str) -> Option<&'a str> {
    let name = name.rsplit('.').next().unwrap();
    let doc = doc.strip_prefix(name)?;
    doc.starts_with('(').then_some(doc)
}

pub(crate) fn get_text_signature_from_internal_doc<'a>(
    name: &str,
    internal_doc: &'a str,
) -> Option<&'a str> {
    find_signature(name, internal_doc).and_then(get_signature)
}

// _PyType_DocWithoutSignature in CPython
fn doc_without_signature<'a>(name: &str, internal_doc: &'a str) -> &'a str {
    // If the doc starts with the type name and a '(', it's a signature
    if let Some(doc_without_sig) = find_signature(name, internal_doc)
        && let Some(signature) = get_signature(doc_without_sig)
    {
        let after_sig = &doc_without_sig[signature.len() + SIGNATURE_END_MARKER.len() - 1..];
        // Return the documentation after the signature, or empty string if none
        return after_sig;
    }
    // If no signature found, return the whole doc
    internal_doc
}

// _PyType_GetDocFromInternalDoc in CPython
pub(crate) fn get_doc_from_internal_doc<'a>(name: &str, internal_doc: &'a str) -> Option<&'a str> {
    let doc = doc_without_signature(name, internal_doc);
    (!doc.is_empty()).then_some(doc)
}

#[cfg(test)]
mod internal_doc_signature_tests {
    use super::{get_doc_from_internal_doc, get_text_signature_from_internal_doc};

    #[test]
    fn signatures_stop_before_a_blank_paragraph() {
        for doc in [
            "f(x\n\ncontinued)\n--\n\nDocumentation.",
            "f(x)\n\nExample: f(y)\n--\n\nDocumentation.",
        ] {
            assert_eq!(get_text_signature_from_internal_doc("f", doc), None);
            assert_eq!(get_doc_from_internal_doc("f", doc), Some(doc));
        }
    }

    #[test]
    fn multiline_signature_and_documentation_keep_their_boundary() {
        let doc = "f($module, x,\n  y=None, /)\n--\n\nFirst.\n\nSecond.";
        assert_eq!(
            get_text_signature_from_internal_doc("mod.f", doc),
            Some("($module, x,\n  y=None, /)")
        );
        assert_eq!(
            get_doc_from_internal_doc("mod.f", doc),
            Some("First.\n\nSecond.")
        );
        assert_eq!(get_doc_from_internal_doc("f", "f()\n--\n\n"), None);
    }
}

pub(crate) fn rendered_item_doc(name: &str, doc: ItemDoc) -> Option<&'static str> {
    if doc.len != 0 {
        return db_doc(doc.offset, doc.len);
    }
    doc.text
        .and_then(|text| get_doc_from_internal_doc(name, text))
}

impl Initializer for PyType {
    type Args = FuncArgs;

    // type_init
    fn slot_init(_zelf: &PyObject, args: FuncArgs, vm: &VirtualMachine) -> PyResult<()> {
        // type.__init__() takes 1 or 3 arguments
        if args.args.len() == 1 && !args.kwargs.is_empty() {
            return Err(vm.new_type_error("type.__init__() takes no keyword arguments"));
        }
        if args.args.len() != 1 && args.args.len() != 3 {
            return Err(vm.new_type_error("type.__init__() takes 1 or 3 arguments"));
        }
        Ok(())
    }

    fn init(_zelf: &Py<Self>, _args: Self::Args, _vm: &VirtualMachine) -> PyResult<()> {
        unreachable!("slot_init is defined")
    }
}

impl GetAttr for PyType {
    fn getattro(zelf: &Py<Self>, name_str: &Py<PyStr>, vm: &VirtualMachine) -> PyResult {
        #[cold]
        fn attribute_error(
            zelf: &Py<PyType>,
            name: &Py<PyStr>,
            vm: &VirtualMachine,
        ) -> PyBaseExceptionRef {
            let (zelf, name) = (zelf.to_owned(), name.to_owned());
            vm.new_attribute_error(move || {
                format!(
                    "type object '{}' has no attribute '{}'",
                    zelf.slot_name(),
                    name,
                )
            })
        }

        let Some(name) = vm.ctx.interned_str(name_str) else {
            return Err(attribute_error(zelf, name_str, vm));
        };
        vm_trace!("type.__getattribute__({:?}, {:?})", zelf, name);
        let mcl = zelf.class();
        let mcl_attr = mcl.get_attr(name);

        if let Some(ref attr) = mcl_attr {
            let attr_class = attr.class();
            let has_descr_set = attr_class.slots.descr_set.load().is_some();
            if has_descr_set {
                let descr_get = attr_class.slots.descr_get.load();
                if let Some(descr_get) = descr_get {
                    return descr_get(
                        attr.as_object(),
                        Some(zelf.as_object()),
                        Some(mcl.as_object()),
                        vm,
                    );
                }
            }
        }

        let zelf_attr = zelf.get_attr(name);

        if let Some(attr) = zelf_attr {
            let descr_get = attr.class().slots().descr_get.load();
            if let Some(descr_get) = descr_get {
                descr_get(attr.as_object(), None, Some(zelf.as_object()), vm)
            } else {
                Ok(attr)
            }
        } else if let Some(attr) = mcl_attr {
            vm.call_if_get_descriptor(&attr, zelf.to_owned().into())
        } else {
            Err(attribute_error(zelf, name_str, vm))
        }
    }
}

#[pyclass]
impl Py<PyType> {
    #[pygetset]
    fn __mro__(&self, vm: &VirtualMachine) -> PyObjectRef {
        let mro = self.mro.read();
        if mro.is_empty() {
            return vm.ctx.none();
        }
        let elements: Vec<PyObjectRef> = mro.iter().map(|x| x.as_object().to_owned()).collect();
        drop(mro);
        vm.ctx.new_tuple(elements).into()
    }

    #[pygetset]
    fn __doc__(&self, vm: &VirtualMachine) -> PyResult {
        // Similar to CPython's type_get_doc
        // For non-heap types (static types), check if there's an internal doc
        let internal_doc = self.slots.doc;
        if !self.slots.flags.has_feature(PyTypeFlags::HEAPTYPE)
            && (internal_doc.text.is_some() || internal_doc.len != 0)
        {
            let doc_str = rendered_item_doc(&self.name(), internal_doc);
            return Ok(doc_str.map_or_else(|| vm.ctx.none(), |doc| vm.ctx.new_str(doc).into()));
        }

        // Check if there's a __doc__ in THIS type's dict only (not MRO)
        // CPython returns None if __doc__ is not in the type's own dict
        if let Some(doc_attr) = self.get_direct_attr(vm.ctx.intern_str("__doc__"), vm) {
            // If it's a descriptor, call its __get__ method
            let descr_get = doc_attr.class().slots().descr_get.load();
            if let Some(descr_get) = descr_get {
                descr_get(doc_attr.as_object(), None, Some(self.as_object()), vm)
            } else {
                Ok(doc_attr)
            }
        } else {
            Ok(vm.ctx.none())
        }
    }

    #[pygetset(setter)]
    fn set___doc__(&self, value: PySetterValue, vm: &VirtualMachine) -> PyResult<()> {
        // Similar to CPython's type_set_doc
        // Check if we can set this special type attribute
        let value = self.check_set_special_type_attr(identifier!(vm, __doc__), value, vm)?;

        let _prev_value = PyType::with_type_lock(vm, || {
            self.modified_inner();
            self.namespace(vm).insert(identifier!(vm, __doc__), value)
        });

        Ok(())
    }

    #[pymethod]
    fn __dir__(&self, vm: &VirtualMachine) -> PyResult<PyList> {
        let dict = PyDict::default();
        object::merge_class_dict(&dict, self.as_object(), vm)?;
        Ok(PyList::from(dict.keys_vec()))
    }

    #[pymethod]
    fn __instancecheck__(&self, instance: PyObjectRef, vm: &VirtualMachine) -> PyResult<bool> {
        // Use real_is_instance to avoid infinite recursion
        instance.real_is_instance(self.as_object(), vm)
    }

    #[pymethod]
    fn __subclasscheck__(&self, subclass: PyObjectRef, vm: &VirtualMachine) -> PyResult<bool> {
        // Use real_is_subclass to avoid going through __subclasscheck__ recursion
        // This matches CPython's type___subclasscheck___impl which calls _PyObject_RealIsSubclass
        subclass.real_is_subclass(self.as_object(), vm)
    }

    #[pyclassmethod]
    fn __subclasshook__(_cls: &Self, _args: FuncArgs, vm: &VirtualMachine) -> PyObjectRef {
        vm.ctx.not_implemented()
    }

    #[pymethod]
    fn mro(&self, vm: &VirtualMachine) -> PyResult<Vec<PyObjectRef>> {
        Ok(mro_implementation(self, vm)?
            .into_iter()
            .map(Into::into)
            .collect())
    }

    #[pygetset]
    fn __bases__(&self, vm: &VirtualMachine) -> PyTupleRef {
        PyType::with_type_lock(vm, || self.bases.read().clone().into_untyped())
    }
    #[pygetset(setter)]
    fn set___bases__(zelf: &Self, value: PySetterValue, vm: &VirtualMachine) -> PyResult<()> {
        // TODO: Assigning to __bases__ is only used in typing.NamedTupleMeta.__new__
        // Rather than correctly re-initializing the class, we are skipping a few steps for now
        let value = zelf.check_set_special_type_attr(identifier!(vm, __bases__), value, vm)?;
        let bases_tuple = value.downcast::<PyTuple>().map_err(|value| {
            vm.new_type_error(format!(
                "can only assign tuple to {}.__bases__, not {}",
                zelf.slot_name(),
                value.class().slot_name()
            ))
        })?;
        if bases_tuple.as_slice().is_empty() {
            return Err(vm.new_type_error(format!(
                "can only assign non-empty tuple to {}.__bases__, not ()",
                zelf.name()
            )));
        }
        for base in bases_tuple.as_slice() {
            if base.downcast_ref::<PyType>().is_none() {
                return Err(vm.new_type_error(format!(
                    "{}.__bases__ must be tuple of classes, not '{}'",
                    zelf.name(),
                    base.class().name()
                )));
            }
        }
        let bases = bases_tuple.try_into_typed::<PyType>(vm)?;

        // Interpreters share the bases and the MRO of a static type.
        if zelf.static_type_index.load(Ordering::Relaxed) != 0 {
            return Err(vm.new_type_error(format!(
                "cannot assign to __bases__ of static type '{}'",
                zelf.name()
            )));
        }

        // Compute the new solid base before committing anything. This also
        // validates the new bases (BASETYPE flag, no instance layout
        // conflict), the same checks type creation performs.
        let new_base = best_base(bases.as_slice(), vm)?.to_owned();

        // Reject reparenting onto a base whose instances have an incompatible
        // object layout.
        compatible_for_assignment(zelf, &new_base, "__bases__", false, vm)?;

        // References released inside the critical section are collected here
        // and dropped after the lock: dropping them inside can run arbitrary
        // code that re-acquires the non-reentrant type mutex.
        let mut retired: Vec<PyObjectRef> = Vec::new();

        // A base swapped out of `zelf.base` may still be observed by
        // concurrent lock-free readers; keep it alive in the frame's
        // temporary refs so they never see a dangling pointer.
        let keep_alive = |type_ref: PyTypeRef, retired: &mut Vec<PyObjectRef>| {
            if let Some(frame) = vm.current_frame() {
                frame
                    .iframe()
                    .cold()
                    .temporary_refs
                    .lock()
                    .push(type_ref.into());
            } else {
                retired.push(type_ref.into());
            }
        };

        let add_as_subclass = |bases: &[PyTypeRef]| {
            let weakref_type = super::PyWeak::static_type();
            for base in bases {
                PyType::push_subclass(
                    &mut base.subclass_list(vm).write(),
                    zelf.as_object()
                        .downgrade_with_weakref_typ_opt(None, weakref_type.to_owned())
                        .unwrap(),
                );
            }
        };

        let remove_as_subclass = |bases: &[PyTypeRef], retired: &mut Vec<PyObjectRef>| {
            for base in bases {
                let mut subclasses = base.subclass_list(vm).write();
                let mut kept = Vec::with_capacity(subclasses.len());
                for weak in subclasses.drain(..) {
                    match weak.upgrade() {
                        Some(obj) if obj.is(zelf.as_object()) => {
                            retired.push(obj);
                            retired.push(weak.into());
                        }
                        Some(obj) => {
                            retired.push(obj);
                            kept.push(weak);
                        }
                        None => retired.push(weak.into()),
                    }
                }
                *subclasses = kept;
            }
        };

        PyType::with_type_lock(vm, || {
            for base in bases.as_slice() {
                if is_subtype_with_mro(&base.mro.read(), base, zelf)
                    || (!base.mro.read().is_empty() && type_is_subtype_base_chain(base, zelf, vm))
                {
                    return Err(vm.new_type_error("a __bases__ item causes an inheritance cycle"));
                }
            }

            let old_bases = core::mem::replace(&mut *zelf.bases.write(), bases.clone());
            let old_base = unsafe { zelf.base.swap(Some(new_base.clone())) };

            // Recursively update the mros of this class and all subclasses,
            // recording the previous mros so a failure can be rolled back.
            fn update_mro_recursively(
                cls: &Py<PyType>,
                undo: &mut Vec<(PyTypeRef, Vec<PyTypeRef>)>,
                vm: &VirtualMachine,
            ) -> PyResult<i32> {
                let old_ptr = cls.mro.read().as_ptr();
                let new_mro = mro_invoke(cls, vm)?;
                if cls.mro.read().as_ptr() != old_ptr {
                    // A nested custom mro() already replaced tp_mro.
                    return Ok(0);
                }
                let old_mro = core::mem::replace(&mut *cls.mro.write(), new_mro);
                undo.push((cls.to_owned(), old_mro));
                type_mro_modified(cls, vm);
                cls.modified_inner();
                let subclasses = PyType::collect_subclass_types(cls.subclass_list(vm));
                for subclass in subclasses {
                    update_mro_recursively(&subclass, undo, vm)?;
                }
                Ok(1)
            }
            let mut undo = Vec::new();
            if let Err(err) = update_mro_recursively(zelf, &mut undo, vm) {
                // Roll back to the previous state. A class reachable through
                // multiple bases is recorded once per visit, so restore in
                // reverse to end with the first-recorded (original) mro.
                for (cls, old_mro) in undo.into_iter().rev() {
                    let failed_mro = core::mem::replace(&mut *cls.mro.write(), old_mro);
                    retired.extend(failed_mro.into_iter().map(Into::into));
                    retired.push(cls.into());
                }
                // Take no action if tp_bases was replaced through reentrance.
                if core::ptr::eq(&**zelf.bases.read(), &*bases) {
                    let failed_bases = core::mem::replace(&mut *zelf.bases.write(), old_bases);
                    if let Some(failed_base) = unsafe { zelf.base.swap(old_base) } {
                        keep_alive(failed_base, &mut retired);
                    }
                    retired.push(failed_bases.into_untyped().into());
                    zelf.modified_inner();
                } else {
                    retired.push(old_bases.into_untyped().into());
                    if let Some(old_base) = old_base {
                        keep_alive(old_base, &mut retired);
                    }
                }
                return Err(err);
            }
            // Retire the replaced mros as well; dropping them here would
            // release them while the lock is held.
            for (cls, old_mro) in undo {
                retired.extend(old_mro.into_iter().map(Into::into));
                retired.push(cls.into());
            }

            // Take no action if tp_bases was replaced through reentrance.
            if core::ptr::eq(&**zelf.bases.read(), &*bases) {
                remove_as_subclass(old_bases.as_slice(), &mut retired);
                add_as_subclass(bases.as_slice());
                zelf.update_subclass_flags_recursive(&vm.ctx);
                zelf.update_all_slots(vm);
            }

            retired.push(old_bases.into_untyped().into());
            if let Some(old_base) = old_base {
                keep_alive(old_base, &mut retired);
            }
            crate::stdlib::_testinternalcapi::note_set_bases();
            Ok(())
        })
    }

    #[pygetset]
    fn __abstractmethods__(zelf: &Self, vm: &VirtualMachine) -> PyResult {
        if zelf.is(vm.ctx.types.type_type) {
            return Err(vm.new_attribute_error("__abstractmethods__"));
        }
        zelf.get_direct_attr(identifier!(vm, __abstractmethods__), vm)
            .ok_or_else(|| vm.new_attribute_error("__abstractmethods__"))
    }

    #[pygetset(setter)]
    fn set___abstractmethods__(&self, value: PySetterValue, vm: &VirtualMachine) -> PyResult<()> {
        let key = identifier!(vm, __abstractmethods__);
        let is_abstract = match &value {
            PySetterValue::Assign(val) => val.try_to_bool(vm)?,
            PySetterValue::Delete => false,
        };
        match value {
            PySetterValue::Assign(val) => {
                PyType::with_type_lock(vm, || {
                    self.modified_inner();
                    let _prev = self.namespace(vm).insert(key, val);
                    self.set_is_abstract(is_abstract);
                });
            }
            PySetterValue::Delete => {
                let removed = PyType::with_type_lock(vm, || {
                    self.modified_inner();
                    let removed = self.namespace(vm).remove(key);
                    if removed.is_some() {
                        self.set_is_abstract(false);
                    }
                    removed
                });
                if removed.is_none() {
                    return Err(vm.new_attribute_error("__abstractmethods__"));
                }
            }
        }
        Ok(())
    }

    #[pygetset]
    pub fn __name__(&self, vm: &VirtualMachine) -> PyStrRef {
        self.name_inner(
            |name| {
                vm.ctx
                    .interned_str(name.rsplit_once('.').map_or(name, |(_, name)| name))
                    .unwrap_or_else(|| {
                        panic!(
                            "static type name must be already interned but {} is not",
                            self.slot_name()
                        )
                    })
                    .to_owned()
            },
            |ext| ext.name.read().clone().into_wtf8(),
        )
    }

    #[pygetset]
    pub fn __qualname__(&self, vm: &VirtualMachine) -> PyObjectRef {
        self.payload.__qualname__(vm)
    }

    #[pygetset(setter)]
    fn set___qualname__(&self, value: PySetterValue, vm: &VirtualMachine) -> PyResult<()> {
        let value = self.check_set_special_type_attr(identifier!(vm, __qualname__), value, vm)?;

        let str_value = value.downcast::<PyStr>().map_err(|value| {
            vm.new_type_error(format!(
                "can only assign string to {}.__qualname__, not '{}'",
                self.slot_name(),
                value.class().slot_name(),
            ))
        })?;
        let str_value = self.name_to_store(str_value, vm);

        let heap_type = self.heaptype_ext.as_ref().ok_or_else(|| {
            vm.new_type_error(format!(
                "cannot set '__qualname__' attribute of immutable type '{}'",
                self.name()
            ))
        })?;

        // Use std::mem::replace to swap the new value in and get the old value out,
        // then drop the old value after releasing the lock
        let _old_qualname = {
            let mut qualname_guard = heap_type.qualname.write();
            core::mem::replace(&mut *qualname_guard, str_value)
        };
        // old_qualname is dropped here, outside the lock scope

        Ok(())
    }

    #[pygetset]
    fn __annotate__(&self, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
        if !self.slots.flags.has_feature(PyTypeFlags::HEAPTYPE) {
            return Err(vm.new_attribute_error(format!(
                "type object '{}' has no attribute '__annotate__'",
                self.name()
            )));
        }

        let annotate_key = identifier!(vm, __annotate__);
        let annotate_func_key = identifier!(vm, __annotate_func__);
        if let Some(annotate) = self.namespace(vm).get(annotate_key) {
            return Ok(annotate);
        }
        if let Some(annotate) = self.namespace(vm).get(annotate_func_key) {
            return Ok(annotate);
        }

        let none = vm.ctx.none();
        let (result, _prev) = PyType::with_type_lock(vm, || {
            if let Some(annotate) = self.namespace(vm).get(annotate_key) {
                return (annotate, None);
            }
            if let Some(annotate) = self.namespace(vm).get(annotate_func_key) {
                return (annotate, None);
            }
            self.modified_inner();
            let prev = self.namespace(vm).insert(annotate_func_key, none.clone());
            (none, prev)
        });
        Ok(result)
    }

    #[pygetset(setter)]
    fn set___annotate__(&self, value: PySetterValue, vm: &VirtualMachine) -> PyResult<()> {
        let value = match value {
            PySetterValue::Delete => {
                return Err(vm.new_type_error("cannot delete __annotate__ attribute"));
            }
            PySetterValue::Assign(v) => v,
        };

        if self.slots.flags.has_feature(PyTypeFlags::IMMUTABLETYPE) {
            return Err(vm.new_type_error(format!(
                "cannot set '__annotate__' attribute of immutable type '{}'",
                self.name()
            )));
        }

        if !vm.is_none(&value) && !value.is_callable() {
            return Err(vm.new_type_error("__annotate__ must be callable or None"));
        }

        let clear_annotations = !vm.is_none(&value);
        let old_annotate = PyType::with_type_lock(vm, || {
            self.modified_inner();
            self.namespace(vm)
                .insert(identifier!(vm, __annotate_func__), value)
        });
        drop(old_annotate);
        // Clear cached annotations only when setting to a new callable.
        if clear_annotations {
            let _old_annotations = PyType::with_type_lock(vm, || {
                self.modified_inner();
                self.namespace(vm)
                    .remove(identifier!(vm, __annotations_cache__))
            });
        }

        Ok(())
    }

    #[pygetset]
    fn __annotations__(&self, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
        let annotations_key = identifier!(vm, __annotations__);
        let annotations_cache_key = identifier!(vm, __annotations_cache__);
        if let Some(annotations) = self.namespace(vm).get(annotations_key) {
            // Ignore the __annotations__ descriptor stored on type itself.
            if !annotations.class().is(vm.ctx.types.getset_type) {
                if vm.is_none(&annotations)
                    || annotations.class().is(vm.ctx.types.dict_type)
                    || self.slots.flags.has_feature(PyTypeFlags::HEAPTYPE)
                {
                    return Ok(annotations);
                }
                return Err(vm.new_attribute_error(format!(
                    "type object '{}' has no attribute '__annotations__'",
                    self.name()
                )));
            }
        }
        if let Some(annotations) = self.namespace(vm).get(annotations_cache_key) {
            if vm.is_none(&annotations)
                || annotations.class().is(vm.ctx.types.dict_type)
                || self.slots.flags.has_feature(PyTypeFlags::HEAPTYPE)
            {
                return Ok(annotations);
            }
            return Err(vm.new_attribute_error(format!(
                "type object '{}' has no attribute '__annotations__'",
                self.name()
            )));
        }

        if !self.slots.flags.has_feature(PyTypeFlags::HEAPTYPE) {
            return Err(vm.new_attribute_error(format!(
                "type object '{}' has no attribute '__annotations__'",
                self.name()
            )));
        }

        // Get __annotate__ and call it if callable
        let annotate = self.__annotate__(vm)?;
        let annotations = if annotate.is_callable() {
            // Call __annotate__(1) where 1 is FORMAT_VALUE
            let result = annotate.call((1i32,), vm)?;
            if !result.downcastable::<PyDict>() {
                return Err(vm.new_type_error(wtf8_concat!(
                    "__annotate__() must return a dict, not ",
                    result.class().fully_qualified_name(vm)?
                )));
            }
            result
        } else {
            vm.ctx.new_dict().into()
        };

        drop(annotate);
        let _old_annotations = PyType::with_type_lock(vm, || {
            self.modified_inner();
            self.namespace(vm)
                .insert(annotations_cache_key, annotations.clone())
        });
        Ok(annotations)
    }

    #[pygetset(setter)]
    fn set___annotations__(
        &self,
        value: crate::function::PySetterValue<PyObjectRef>,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        if self.slots.flags.has_feature(PyTypeFlags::IMMUTABLETYPE) {
            return Err(vm.new_type_error(format!(
                "cannot set '__annotations__' attribute of immutable type '{}'",
                self.name()
            )));
        }

        let deleting = matches!(&value, PySetterValue::Delete);
        let (has_annotations, old_annotations) = PyType::with_type_lock(vm, || {
            self.modified_inner();
            let has_annotations = self
                .namespace(vm)
                .contains(identifier!(vm, __annotations__));
            let key = if has_annotations {
                identifier!(vm, __annotations__)
            } else {
                identifier!(vm, __annotations_cache__)
            };
            let old_annotations = match value {
                crate::function::PySetterValue::Assign(value) => {
                    self.namespace(vm).insert(key, value)
                }
                crate::function::PySetterValue::Delete => self.namespace(vm).remove(key),
            };
            (has_annotations, old_annotations)
        });
        if deleting && old_annotations.is_none() {
            return Err(vm.new_attribute_error("__annotations__"));
        }
        drop(old_annotations);
        if has_annotations {
            let _old_cache = PyType::with_type_lock(vm, || {
                self.modified_inner();
                self.namespace(vm)
                    .remove(identifier!(vm, __annotations_cache__))
            });
        }
        for key in [
            identifier!(vm, __annotate_func__),
            identifier!(vm, __annotate__),
        ] {
            let _old_annotate = PyType::with_type_lock(vm, || {
                self.modified_inner();
                self.namespace(vm).remove(key)
            });
        }

        Ok(())
    }

    #[pygetset]
    pub fn __module__(&self, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
        self.payload.__module__(vm)
    }

    #[pygetset(setter)]
    fn set___module__(&self, value: PySetterValue, vm: &VirtualMachine) -> PyResult<()> {
        let value = self.check_set_special_type_attr(identifier!(vm, __module__), value, vm)?;
        let _prev_values = PyType::with_type_lock(vm, || {
            self.modified_inner();
            let removed = self.namespace(vm).remove(identifier!(vm, __firstlineno__));
            let prev = self
                .namespace(vm)
                .insert(identifier!(vm, __module__), value);
            (removed, prev)
        });
        Ok(())
    }

    #[pyclassmethod(text_signature = "($cls, name, bases, /, **kwds)")]
    fn __prepare__(_cls: PyTypeRef, _args: PrepareArgs, vm: &VirtualMachine) -> PyDictRef {
        vm.ctx.new_dict()
    }

    #[pymethod]
    fn __subclasses__(&self, vm: &VirtualMachine) -> PyList {
        let mut subclasses = self.subclass_list(vm).write();
        subclasses.retain(|x| x.upgrade().is_some());
        PyList::from(
            subclasses
                .iter()
                .filter_map(|x| x.upgrade())
                .collect::<Vec<_>>(),
        )
    }

    #[pygetset]
    fn __dict__(zelf: PyRef<PyType>) -> PyMappingProxy {
        PyMappingProxy::from(zelf)
    }

    #[pygetset(setter)]
    fn set___dict__(&self, _value: PyObjectRef, vm: &VirtualMachine) -> PyResult<()> {
        Err(vm.new_attribute_error(format!(
            "attribute '__dict__' of '{}' objects is not writable",
            self.name()
        )))
    }

    #[pygetset(setter)]
    fn set___name__(&self, value: PySetterValue, vm: &VirtualMachine) -> PyResult<()> {
        let value = self.check_set_special_type_attr(identifier!(vm, __name__), value, vm)?;
        let name = value.downcast::<PyStr>().map_err(|value| {
            vm.new_type_error(format!(
                "can only assign string to {}.__name__, not '{}'",
                self.slot_name(),
                value.class().slot_name(),
            ))
        })?;
        if name.as_bytes().contains(&0) {
            return Err(vm.new_value_error("type name must not contain null characters"));
        }
        let name = self.name_to_store(name, vm).try_into_utf8(vm)?;

        let heap_type = self.heaptype_ext.as_ref().ok_or_else(|| {
            vm.new_type_error(format!(
                "cannot set '__name__' attribute of immutable type '{}'",
                self.slot_name()
            ))
        })?;

        // Use std::mem::replace to swap the new value in and get the old value out,
        // then drop the old value after releasing the lock
        let _old_name = {
            let mut name_guard = heap_type.name.write();
            core::mem::replace(&mut *name_guard, name)
        };
        // old_name is dropped here, outside the lock scope

        Ok(())
    }

    #[pygetset]
    fn __text_signature__(&self, vm: &VirtualMachine) -> Option<String> {
        let name = self.name();
        if let Some(text) = self.slots.doc.text
            && let Some(signature) = get_text_signature_from_internal_doc(&name, text)
        {
            return Some(signature.to_string());
        }
        if self.slots.flags.has_feature(PyTypeFlags::HEAPTYPE)
            && let Some(doc_attr) = self.get_direct_attr(identifier!(vm, __doc__), vm)
            && let Some(doc) = doc_attr.downcast_ref::<PyStr>()
            && let Some(doc) = doc.to_str()
            && let Some(signature) = get_text_signature_from_internal_doc(&name, doc)
        {
            return Some(signature.to_string());
        }
        None
    }

    #[pygetset]
    fn __type_params__(&self, vm: &VirtualMachine) -> PyObjectRef {
        let key = identifier!(vm, __type_params__);
        if let Some(params) = self.namespace(vm).get(key)
            // Builtin type namespaces store the getset wrapper under this
            // name; heap types store the actual value.
            && !params.class().is(vm.ctx.types.getset_type)
        {
            return params;
        }
        vm.ctx.empty_tuple.clone().into()
    }

    #[pygetset(setter)]
    fn set___type_params__(&self, value: PySetterValue, vm: &VirtualMachine) -> PyResult<()> {
        let key = identifier!(vm, __type_params__);
        let value = self.check_set_special_type_attr(key, value, vm)?;
        let _prev_value = PyType::with_type_lock(vm, || {
            self.modified_inner();
            self.namespace(vm).insert(key, value)
        });
        Ok(())
    }
}

impl SetAttr for PyType {
    fn setattro(
        zelf: &Py<Self>,
        attr_name: &Py<PyStr>,
        value: PySetterValue,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        let attr_name = vm.ctx.intern_str(attr_name.as_wtf8());
        if zelf.slots().flags.has_feature(PyTypeFlags::IMMUTABLETYPE) {
            return Err(vm.new_type_error(format!(
                "cannot set '{}' attribute of immutable type '{}'",
                attr_name,
                zelf.slot_name()
            )));
        }
        if let Some(attr) = zelf.get_class_attr(attr_name) {
            let descr_set = attr.class().slots().descr_set.load();
            if let Some(descriptor) = descr_set {
                return descriptor(&attr, zelf.to_owned().into(), value, vm);
            }
        }
        let assign = value.is_assign();

        // Drop old value OUTSIDE the type lock to avoid deadlock:
        // dropping may trigger weakref callbacks → method calls →
        // LOAD_ATTR specialization → version_for_specialization → type lock.
        let _prev_value = Self::with_type_lock(vm, || {
            // Invalidate inline caches before modifying attributes.
            // This ensures other threads see the version invalidation before
            // any attribute changes, preventing use-after-free of cached descriptors.
            zelf.modified_inner();

            let prev_value = if let PySetterValue::Assign(value) = value {
                zelf.namespace(vm).insert(attr_name, value)
            } else {
                let prev_value = zelf.namespace(vm).remove(attr_name);
                if prev_value.is_none() {
                    let exc = vm.new_attribute_error(format!(
                        "type object '{}' has no attribute '{}'",
                        zelf.name(),
                        attr_name,
                    ));
                    vm.set_attribute_error_context(
                        &exc,
                        zelf.to_owned().into(),
                        attr_name.to_owned(),
                    );
                    return Err(exc);
                }
                prev_value
            };

            // Keep the slot-table rewrite inside the same transaction as the
            // dict mutation and version invalidation.
            if attr_name.as_wtf8().starts_with("__") && attr_name.as_wtf8().ends_with("__") {
                if assign {
                    zelf.update_slot::<true>(attr_name, vm);
                } else {
                    zelf.update_slot::<false>(attr_name, vm);
                }
            }
            Ok(prev_value)
        })?;
        Ok(())
    }
}

impl Callable for PyType {
    type Args = FuncArgs;
    fn call(zelf: &Py<Self>, args: FuncArgs, vm: &VirtualMachine) -> PyResult {
        vm_trace!("type_call: {:?}", zelf);

        if zelf.is(vm.ctx.types.type_type) {
            let num_args = args.args.len();
            if num_args == 1 && args.kwargs.is_empty() {
                return Ok(args.args[0].obj_type());
            }
            if num_args != 3 {
                return Err(vm.new_type_error("type() takes 1 or 3 arguments"));
            }
        }

        let Some(slot_new) = zelf.slots().new.load() else {
            return Err(
                vm.new_type_error(format!("cannot create '{}' instances", zelf.slots().name))
            );
        };

        // Both the new and init slots consume args, so the init call gets a
        // separate copy prepared before slot_new runs.
        let init_args = if args.is_empty() {
            // Even cloning empty args costs a kwargs map clone; a default
            // FuncArgs is indistinguishable from such a clone.
            FuncArgs::default()
        } else {
            // Skip the clone when no init call can follow: the class has no
            // init slot, is not `type` itself, and its new slot is a native
            // function. new_wrapper is excluded because a Python `__new__`
            // can install an `__init__` on the class or return an instance
            // of another class while it runs.
            // The address comparison is against the single new_wrapper fn item,
            // so a mismatch is conservative: if it ever compared unequal for the
            // wrapper it would only take the slower cloning path, never the fast
            // path incorrectly.
            if zelf.slots().init.load().is_none()
                && !zelf.is(vm.ctx.types.type_type)
                && crate::types::fn_addr(slot_new)
                    != crate::types::fn_addr(crate::types::new_wrapper as crate::types::NewFunc)
            {
                return slot_new(zelf.to_owned(), args, vm);
            }
            args.clone()
        };

        let obj = slot_new(zelf.to_owned(), args, vm)?;

        if !obj.class().fast_issubclass(zelf) {
            return Ok(obj);
        }

        if let Some(init_method) = obj.class().slots().init.load() {
            init_method(&obj, init_args, vm)?;
        }
        Ok(obj)
    }
}

impl AsNumber for PyType {
    fn as_number() -> &'static PyNumberMethods {
        static AS_NUMBER: PyNumberMethods = PyNumberMethods {
            or: Some(|a, b, vm| or_(a.to_owned(), b.to_owned(), vm)),
            ..PyNumberMethods::NOT_IMPLEMENTED
        };
        &AS_NUMBER
    }
}

impl PyType {
    #[inline]
    fn repr_str(zelf: &Py<Self>, vm: &VirtualMachine) -> String {
        // A missing `__module__` is not an error here.
        let module = zelf.__module__(vm).ok();
        let module = module
            .as_ref()
            .and_then(|m| m.downcast_ref::<PyStr>())
            .map(|m| m.as_wtf8());

        match module {
            Some(module) if module != "builtins" => {
                let qualname = zelf.__qualname__(vm);
                let qualname = qualname.downcast_ref::<PyStr>().map(|n| n.as_wtf8());
                let name = zelf.name();
                let qualname = qualname.unwrap_or_else(|| name.as_ref());
                format!("<class '{module}.{qualname}'>")
            }
            _ => format!("<class '{}'>", zelf.slot_name()),
        }
    }
}

// = get_builtin_base_with_dict
fn get_builtin_base_with_dict(typ: &Py<PyType>, vm: &VirtualMachine) -> Option<PyTypeRef> {
    let mut current = Some(typ.to_owned());
    while let Some(t) = current {
        // In CPython: type->tp_dictoffset != 0 && !(type->tp_flags & Py_TPFLAGS_HEAPTYPE)
        // Special case: type itself is a builtin with dict support
        if t.is(vm.ctx.types.type_type) {
            return Some(t);
        }
        // We check HAS_DICT flag (equivalent to tp_dictoffset != 0) and HEAPTYPE
        if t.slots.flags.has_feature(PyTypeFlags::HAS_DICT)
            && !t.slots.flags.has_feature(PyTypeFlags::HEAPTYPE)
        {
            return Some(t);
        }
        current = t.base.load_owned();
    }
    None
}

// = get_dict_descriptor
fn get_dict_descriptor(base: &Py<PyType>, vm: &VirtualMachine) -> Option<PyObjectRef> {
    let dict_attr = identifier!(vm, __dict__);
    // Use _PyType_Lookup (which is lookup_ref in RustPython)
    base.lookup_ref(dict_attr, vm)
}

// = raise_dict_descr_error
fn raise_dict_descriptor_error(obj: &PyObject, vm: &VirtualMachine) -> PyBaseExceptionRef {
    vm.new_type_error(format!(
        "this __dict__ descriptor does not support '{}' objects",
        obj.class().name()
    ))
}

fn subtype_get_dict(obj: PyObjectRef, vm: &VirtualMachine) -> PyResult {
    let base = get_builtin_base_with_dict(obj.class(), vm);

    if let Some(base_type) = base {
        if let Some(descr) = get_dict_descriptor(&base_type, vm) {
            // Call the descriptor's tp_descr_get
            vm.call_get_descriptor(&descr, &obj)
                .unwrap_or_else(|| Err(raise_dict_descriptor_error(&obj, vm)))
        } else {
            Err(raise_dict_descriptor_error(&obj, vm))
        }
    } else {
        // PyObject_GenericGetDict
        object::object_get_dict(obj, vm).map(Into::into)
    }
}

// = subtype_setdict
fn subtype_set_dict(obj: PyObjectRef, value: PySetterValue, vm: &VirtualMachine) -> PyResult<()> {
    let base = get_builtin_base_with_dict(obj.class(), vm);

    if let Some(base_type) = base {
        if let Some(descr) = get_dict_descriptor(&base_type, vm) {
            // Call the descriptor's tp_descr_set
            let descr_set = descr
                .class()
                .slots
                .descr_set
                .load()
                .ok_or_else(|| raise_dict_descriptor_error(&obj, vm))?;
            descr_set(&descr, obj, value, vm)
        } else {
            Err(raise_dict_descriptor_error(&obj, vm))
        }
    } else {
        // _PyObject_SetDict
        object::object_set_dict(obj, value, vm)?;
        Ok(())
    }
}

// subtype_get_weakref
fn subtype_get_weakref(obj: PyObjectRef, vm: &VirtualMachine) -> PyResult {
    if !obj
        .class()
        .slots
        .flags
        .has_feature(PyTypeFlags::HAS_WEAKREF)
    {
        return Err(vm.new_attribute_error("This object has no __weakref__"));
    }
    // Return the first weakref in the weakref list, or None
    let weakref = obj.get_weakrefs();
    Ok(weakref.unwrap_or_else(|| vm.ctx.none()))
}

/*
 * The magical type type
 */

// Types can be visible to custom mro/__classcell__ code during initialization.
// A missing new slot or constructor implementation leaves ordinary call as fallback.
fn resolve_type_vectorcall(obj: &PyObject) -> Option<VectorCallFunc> {
    let typ = obj.downcast_ref::<PyType>()?;
    typ.slots.new.load()?;
    typ.slots.constructor_vectorcall.load()
}

/// Vectorcall for type's own constructor (PEP 590).
fn vectorcall_type(
    zelf_obj: &PyObject,
    args: Vec<PyObjectRef>,
    nargs: usize,
    kwnames: Option<&[PyObjectRef]>,
    vm: &VirtualMachine,
) -> PyResult {
    let zelf: &Py<PyType> = zelf_obj.downcast_ref().unwrap();

    // type(x) fast path: single positional arg, no kwargs
    if zelf.is(vm.ctx.types.type_type) {
        let no_kwargs = kwnames.is_none_or(|kw| kw.is_empty());
        if nargs == 1 && no_kwargs {
            return Ok(args[0].obj_type());
        }
    }

    // Fallback: construct FuncArgs and use standard call
    let func_args = FuncArgs::from_vectorcall_owned(args, nargs, kwnames, vm)?;
    PyType::call(zelf, func_args, vm)
}

pub(crate) fn init(ctx: &'static Context) {
    PyType::extend_class(ctx, ctx.types.type_type);
    ctx.types
        .type_type
        .slots
        .constructor_vectorcall
        .store(Some(vectorcall_type));
    ctx.types
        .type_type
        .slots
        .vectorcall_resolver
        .store(Some(resolve_type_vectorcall));
    ctx.types
        .type_type
        .slots
        .flags
        .insert(PyTypeFlags::HAVE_VECTORCALL);
}

pub(crate) fn call_slot_new(
    typ: &Py<PyType>,
    subtype: PyTypeRef,
    args: FuncArgs,
    vm: &VirtualMachine,
) -> PyResult {
    // Check DISALLOW_INSTANTIATION flag on subtype (the type being instantiated)
    if subtype
        .slots
        .flags
        .has_feature(PyTypeFlags::DISALLOW_INSTANTIATION)
    {
        return Err(vm.new_type_error(format!("cannot create '{}' instances", subtype.slot_name())));
    }

    // "is not safe" check (tp_new_wrapper logic)
    // Check that the user doesn't do something silly and unsafe like
    // object.__new__(dict). To do this, we check that the most derived base
    // that owns a real tp_new is this type. Walking past the types whose slot
    // is only the dynamic wrapper, rather than past every heap type, keeps a
    // heap type that carries its own tp_new, as one built from a C spec does,
    // from being skipped.
    let mut staticbase = subtype.clone();
    while staticbase
        .slots
        .new
        .load()
        .map(|f| crate::types::fn_addr(f))
        == Some(crate::types::fn_addr(
            crate::types::new_wrapper as crate::types::NewFunc,
        ))
    {
        match staticbase.base.load_owned() {
            Some(base) => staticbase = base,
            None => break,
        }
    }

    // Check if staticbase's tp_new differs from typ's tp_new. Compare what the
    // slot dispatches to, so that two types reached through the same C
    // trampoline are still told apart by their C functions.
    if typ.slots.new_identity() != staticbase.slots.new_identity() {
        return Err(vm.new_type_error(format!(
            "{}.__new__({}) is not safe, use {}.__new__()",
            typ.slot_name(),
            subtype.slot_name(),
            staticbase.slot_name()
        )));
    }

    let slot_new = typ
        .slots
        .new
        .load()
        .expect("Should be able to find a new slot somewhere in the mro");
    slot_new(subtype, args, vm)
}

pub(crate) fn or_(zelf: PyObjectRef, other: PyObjectRef, vm: &VirtualMachine) -> PyResult {
    union_::or_op(zelf, other, vm)
}

fn take_next_base(bases: &mut [Vec<PyTypeRef>]) -> Option<PyTypeRef> {
    for base in bases.iter() {
        let head = base[0].clone();
        if !bases.iter().any(|x| x[1..].iter().any(|x| x.is(&head))) {
            // Remove from other heads.
            for item in bases.iter_mut() {
                if item[0].is(&head) {
                    item.remove(0);
                }
            }

            return Some(head);
        }
    }

    None
}

fn linearise_mro(mut bases: Vec<Vec<PyTypeRef>>) -> Result<Vec<PyTypeRef>, String> {
    vm_trace!("Linearise MRO: {:?}", bases);

    let mut result = vec![];
    while !bases.is_empty() {
        let head = take_next_base(&mut bases).ok_or_else(|| {
            // Take the head class of each class here. Now that we have reached the problematic bases.
            // Because this failed, we assume the lists cannot be empty.
            format!(
                "Cannot create a consistent method resolution order (MRO) for bases {}",
                bases
                    .iter()
                    .map(|x| x.first().unwrap())
                    .unique_by(|x| x.get_id())
                    .format(", ")
            )
        })?;

        result.push(head);

        bases.retain(|x| !x.is_empty());
    }
    Ok(result)
}

fn calculate_meta_class(
    metatype: PyTypeRef,
    bases: &[PyTypeRef],
    vm: &VirtualMachine,
) -> PyResult<PyTypeRef> {
    // = _PyType_CalculateMetaclass
    let mut winner = metatype;
    for base in bases {
        let base_type = base.class();

        // First try fast_issubclass for PyType instances
        if winner.fast_issubclass(base_type) {
            continue;
        } else if base_type.fast_issubclass(&winner) {
            winner = base_type.to_owned();
            continue;
        }

        // If fast_issubclass didn't work, fall back to general is_subclass
        // This handles cases where metaclasses are not PyType subclasses
        let winner_is_subclass = winner.as_object().is_subclass(base_type.as_object(), vm)?;
        if winner_is_subclass {
            continue;
        }

        let base_type_is_subclass = base_type.as_object().is_subclass(winner.as_object(), vm)?;
        if base_type_is_subclass {
            winner = base_type.to_owned();
            continue;
        }

        return Err(vm.new_type_error(
            "metaclass conflict: the metaclass of a derived class must be a (non-strict) subclass \
             of the metaclasses of all its bases",
        ));
    }
    Ok(winner)
}

fn type_is_subtype_base_chain(a: &Py<PyType>, b: &Py<PyType>, vm: &VirtualMachine) -> bool {
    let mut current = Some(a);
    while let Some(typ) = current {
        if typ.is(b) {
            return true;
        }
        current = typ.base.deref();
    }
    b.is(vm.ctx.types.object_type)
}

fn mro_implementation(typ: &Py<PyType>, vm: &VirtualMachine) -> PyResult<Vec<PyTypeRef>> {
    for base in typ.bases.read().as_slice() {
        if base.mro.read().is_empty() {
            return Err(vm.new_type_error(format!(
                "Cannot extend an incomplete type '{}'",
                base.name()
            )));
        }
    }
    let mut mro =
        PyType::resolve_mro(typ.bases.read().as_slice()).map_err(|msg| vm.new_type_error(msg))?;
    mro.insert(0, typ.to_owned());
    Ok(mro)
}

fn mro_check(typ: &Py<PyType>, mro: &[PyObjectRef], vm: &VirtualMachine) -> PyResult<()> {
    let solid = solid_base(typ, vm).to_owned();
    for obj in mro {
        let Some(base) = obj.downcast_ref::<PyType>() else {
            return Err(vm.new_type_error(format!(
                "mro() returned a non-class ('{}')",
                obj.class().name()
            )));
        };
        if !is_subtype_with_mro(&solid.mro.read(), &solid, solid_base(base, vm)) {
            return Err(vm.new_type_error(format!(
                "mro() returned base with unsuitable layout ('{}')",
                base.slot_name()
            )));
        }
    }
    Ok(())
}

fn mro_invoke(typ: &Py<PyType>, vm: &VirtualMachine) -> PyResult<Vec<PyTypeRef>> {
    let custom = !typ.class().is(vm.ctx.types.type_type);
    if !custom {
        return mro_implementation(typ, vm);
    }

    let mro_result = vm.call_special_method(typ.as_object(), identifier!(vm, mro), ())?;
    let items: Vec<PyObjectRef> = mro_result.try_to_value(vm)?;
    if items.is_empty() {
        return Err(vm.new_type_error("type MRO must not be empty"));
    }
    mro_check(typ, &items, vm)?;
    items
        .into_iter()
        .map(|obj| {
            obj.downcast::<PyType>().map_err(|obj| {
                vm.new_type_error(format!(
                    "mro() returned a non-class ('{}')",
                    obj.class().name()
                ))
            })
        })
        .collect()
}

// Called under the existing type lock after publishing an MRO. Match
// type_mro_modified() for both tp_mro and tp_bases: disabling is permanent,
// including when a later __bases__ update restores an ordinary hierarchy.
fn type_mro_modified(typ: &Py<PyType>, vm: &VirtualMachine) {
    let custom_mro = !typ.class().is(vm.ctx.types.type_type)
        && match (
            typ.class()
                .find_name_in_mro_uncached(identifier!(vm, mro), vm),
            vm.ctx
                .types
                .type_type
                .find_name_in_mro_uncached(identifier!(vm, mro), vm),
        ) {
            (Some(actual), Some(default)) => !actual.is(&default),
            (None, None) => false,
            _ => true,
        };
    let mro = typ.mro_collect();
    let bases = typ.bases.read().clone();
    let disabled = custom_mro
        || mro.iter().chain(bases.as_slice().iter()).any(|base| {
            base.tp_versions_used.load(Ordering::Acquire) >= ATTR_CACHE_UNUSED
                || !is_subtype_with_mro(&mro, typ, base)
        });
    if disabled {
        // Retire the old tag before disabling assignment: modified_inner()
        // needs that tag to clear existing MCACHE entries and descendants.
        typ.modified_inner();
        if let Some(ext) = typ.heaptype_ext.as_ref() {
            ext.specialization_cache.invalidate_for_type_modified();
        }
        typ.tp_versions_used
            .store(ATTR_CACHE_UNUSED, Ordering::Release);
    }
}

fn mro_internal(typ: &Py<PyType>, vm: &VirtualMachine) -> PyResult<i32> {
    let old_ptr = typ.mro.read().as_ptr();
    let new_mro = mro_invoke(typ, vm)?;
    PyType::with_type_lock(vm, || {
        if typ.mro.read().as_ptr() != old_ptr {
            return Ok(0);
        }
        *typ.mro.write() = new_mro;
        type_mro_modified(typ, vm);
        typ.modified_inner();
        Ok(1)
    })
}

/// Returns true if the two types have different instance layouts.
fn shape_differs(t1: &Py<PyType>, t2: &Py<PyType>) -> bool {
    // Prefix member cells do not change basicsize, but still make a base
    // solid: unrelated slotted bases cannot share the same member indexes.
    t1.slots.basicsize != t2.slots.basicsize
        || t1.slots.itemsize != t2.slots.itemsize
        || t1.slots.member_count != t2.slots.member_count
}

fn solid_base<'a>(typ: &'a Py<PyType>, vm: &VirtualMachine) -> &'a Py<PyType> {
    let base = if let Some(base) = typ.base.deref() {
        solid_base(base, vm)
    } else {
        vm.ctx.types.object_type
    };

    if shape_differs(typ, base) { typ } else { base }
}

fn best_base<'a>(bases: &'a [PyTypeRef], vm: &VirtualMachine) -> PyResult<&'a Py<PyType>> {
    let mut base: Option<&Py<PyType>> = None;
    let mut winner: Option<&Py<PyType>> = None;

    for base_i in bases {
        // if !base_i.fast_issubclass(vm.ctx.types.type_type) {
        //     println!("base_i type : {}", base_i.name());
        //     return Err(vm.new_type_error("best must be types".into()));
        // }

        if !base_i.slots.flags.has_feature(PyTypeFlags::BASETYPE) {
            return Err(vm.new_type_error(format!(
                "type '{}' is not an acceptable base type",
                base_i.slot_name()
            )));
        }

        let candidate = solid_base(base_i, vm);
        if winner.is_none() {
            winner = Some(candidate);
            base = Some(&**base_i);
        } else if winner.unwrap().fast_issubclass(candidate) {
            // Do nothing
        } else if candidate.fast_issubclass(winner.unwrap()) {
            winner = Some(candidate);
            base = Some(&**base_i);
        } else {
            return Err(vm.new_type_error("multiple bases have instance layout conflict"));
        }
    }

    debug_assert!(base.is_some());
    Ok(base.unwrap())
}

fn type_has_dict(typ: &Py<PyType>) -> bool {
    typ.slots.flags.has_feature(PyTypeFlags::HAS_DICT)
}

fn type_has_weakref(typ: &Py<PyType>) -> bool {
    typ.slots.flags.has_feature(PyTypeFlags::HAS_WEAKREF)
}

/// Returns true if `child` adds no instance layout of its own beyond its base,
/// so the base can stand in for it when comparing object layouts.
fn compatible_with_base(child: &Py<PyType>, set_class: bool) -> bool {
    let Some(parent) = child.base.deref() else {
        return false;
    };
    child.slots.basicsize == parent.slots.basicsize
        && child.slots.itemsize == parent.slots.itemsize
        && child.slots.member_count == parent.slots.member_count
        && (!set_class
            || (type_has_dict(child) == type_has_dict(parent)
                && type_has_weakref(child) == type_has_weakref(parent)))
}

/// Walk up to the most derived base that actually fixes the instance layout.
fn layout_solid_base(mut typ: &Py<PyType>, set_class: bool) -> &Py<PyType> {
    while compatible_with_base(typ, set_class) {
        typ = typ.base.deref().unwrap();
    }
    typ
}

/// Returns true if `a` and `b`, which share the same base, added the same
/// instance layout (`__dict__`, `__weakref__`, and `__slots__`).
///
/// Those additions live outside `basicsize`, so a type that is larger than its
/// base has a native payload of its own. Such payloads are never
/// interchangeable, even when their sizes happen to be equal.
fn same_slots_added(a: &Py<PyType>, b: &Py<PyType>, set_class: bool) -> bool {
    let adds_payload = |typ: &Py<PyType>| {
        typ.base.deref().is_none_or(|base| {
            typ.slots.basicsize != base.slots.basicsize || typ.slots.itemsize != base.slots.itemsize
        })
    };
    if adds_payload(a)
        || adds_payload(b)
        || a.slots.member_count != b.slots.member_count
        || (set_class
            && (type_has_dict(a) != type_has_dict(b) || type_has_weakref(a) != type_has_weakref(b)))
    {
        return false;
    }
    match (
        a.heaptype_ext.as_ref().and_then(|e| e.slots.as_ref()),
        b.heaptype_ext.as_ref().and_then(|e| e.slots.as_ref()),
    ) {
        (Some(x), Some(y)) => {
            x.as_slice().len() == y.as_slice().len()
                && x.as_slice()
                    .iter()
                    .zip(y.as_slice().iter())
                    .all(|(p, q)| p.as_wtf8() == q.as_wtf8())
        }
        _ => true,
    }
}

/// Validates the layout for `__class__` or `__bases__` assignment. For a base
/// change, `original` is the existing class whose allocation must remain valid.
///
/// `attr` names the attribute being assigned for the error message; the
/// message reports the new type first and the replaced type or base second.
pub(crate) fn compatible_for_assignment(
    original: &Py<PyType>,
    new_to: &Py<PyType>,
    attr: &str,
    set_class: bool,
    vm: &VirtualMachine,
) -> PyResult<()> {
    let old_base = if set_class {
        None
    } else {
        original.base.load_owned()
    };
    let old_to = old_base.as_deref().unwrap_or(original);
    // Reparenting leaves the class's prefix allocation unchanged. A new base
    // may use its existing dict/weakref storage, but cannot require storage
    // the class never allocated. Payload size and member slots are checked
    // separately against the old base, not against the class's own additions.
    let storage_compatible = set_class
        || ((!type_has_dict(new_to) || type_has_dict(original))
            && (!type_has_weakref(new_to) || type_has_weakref(original)));
    let newbase = layout_solid_base(new_to, set_class);
    let oldbase = layout_solid_base(old_to, set_class);
    let bases_equal = match (newbase.base.deref(), oldbase.base.deref()) {
        (Some(x), Some(y)) => x.is(y),
        (None, None) => true,
        _ => false,
    };
    let compatible = storage_compatible
        && (newbase.is(oldbase)
            || (bases_equal
                && (set_class
                    || (newbase.heaptype_ext.is_some() && oldbase.heaptype_ext.is_some()))
                && same_slots_added(newbase, oldbase, set_class)));
    if compatible {
        return Ok(());
    }
    Err(vm.new_type_error(format!(
        "{attr} assignment: '{}' object layout differs from '{}'",
        new_to.name(),
        old_to.name()
    )))
}

/// Apply Python name mangling for private attributes.
/// `__x` becomes `_ClassName__x` if inside a class.
fn mangle_name(class_name: &str, name: &str) -> String {
    // Only mangle names starting with __ and not ending with __
    if !name.starts_with("__") || name.ends_with("__") || name.contains('.') {
        return name.to_string();
    }
    // Strip leading underscores from class name
    let class_name = class_name.trim_start_matches('_');
    format!("_{class_name}{name}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_type_state_drop_unlinks_only_its_weakrefs() {
        crate::Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let typ = vm.ctx.types.int_type;
            let live_ref = typ.as_object().downgrade(None, vm).unwrap();
            let state = StaticTypesState::default();
            let index = typ.static_type_index.load(Ordering::Relaxed);
            let retired_ref = state.slot(index).weaklist.add(
                typ.as_object(),
                vm.ctx.types.weakref_type.to_owned(),
                true,
                false,
                None,
                None,
            );
            assert!(!retired_ref.is_dead());

            drop(state);

            assert!(retired_ref.is_dead());
            assert!(!live_ref.is_dead());
        });
    }

    #[test]
    fn type_cache_rejects_invalidated_versions() {
        let entry = TypeCacheEntry::new();
        let type_version = AtomicU32::new(1);
        assert_eq!(entry.matching_version(&type_version), None);

        entry.version.store(1, Ordering::Release);
        // A valid negative cache entry has a null value and a nonzero version.
        assert!(entry.value.load(Ordering::Acquire).is_null());
        assert_eq!(entry.matching_version(&type_version), Some(1));

        type_version.store(2, Ordering::Release);
        assert_eq!(entry.matching_version(&type_version), None);

        // Model invalidation after a reader has selected the cache entry.
        type_version.store(0, Ordering::Release);
        assert_eq!(entry.matching_version(&type_version), None);
        entry.begin_write();
        entry.version.store(0, Ordering::Release);
        entry.clear_value();
        entry.end_write();
        let sequence = entry.begin_read();
        assert_eq!(entry.matching_version(&type_version), None);
        assert!(entry.end_read(sequence));
    }

    fn map_ids(obj: Result<Vec<PyTypeRef>, String>) -> Result<Vec<usize>, String> {
        Ok(obj?.into_iter().map(|x| x.get_id()).collect())
    }

    #[test]
    fn linearise() {
        let context = Context::genesis();
        let object = context.types.object_type.to_owned();
        let type_type = context.types.type_type.to_owned();

        let a = PyType::new_heap(
            "A",
            vec![object.clone()],
            PyAttributes::default(),
            Default::default(),
            type_type.clone(),
            context,
        )
        .unwrap();
        let b = PyType::new_heap(
            "B",
            vec![object.clone()],
            PyAttributes::default(),
            Default::default(),
            type_type,
            context,
        )
        .unwrap();

        assert_eq!(
            map_ids(linearise_mro(vec![
                vec![object.clone()],
                vec![object.clone()]
            ])),
            map_ids(Ok(vec![object.clone()]))
        );
        assert_eq!(
            map_ids(linearise_mro(vec![
                vec![a.clone(), object.clone()],
                vec![b.clone(), object.clone()],
            ])),
            map_ids(Ok(vec![a, b, object]))
        );
    }

    #[test]
    fn version_invalidation_makes_stale_cache_entry_unreachable() {
        crate::Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let typ = PyType::new_simple_heap(
                "TypeCacheInvalidationTest",
                vm.ctx.types.object_type,
                &vm.ctx,
            )
            .unwrap();
            let name = vm.ctx.intern_str("cached_value");
            let initial: PyObjectRef = vm.ctx.new_int(1).into();
            let replacement: PyObjectRef = vm.ctx.new_int(2).into();
            typ.set_attr(name, initial.clone());

            let (cached, old_version) = typ.lookup_ref_and_version_interned(name, vm);
            assert!(cached.is_some_and(|value| value.is(&initial)));
            assert_ne!(old_version, 0);
            let old_entry = &vm.state.types.cache.entries[type_cache_hash(old_version, name)];
            assert_eq!(old_entry.version.load(Ordering::Acquire), old_version);

            typ.set_attr(name, replacement.clone());

            assert_eq!(typ.tp_version_tag.load(Ordering::Acquire), 0);
            assert_eq!(
                old_entry.version.load(Ordering::Acquire),
                old_version,
                "per-type invalidation should leave the unreachable old cache entry in place"
            );

            typ.assign_specific_version(old_version);
            assert_eq!(typ.tp_version_tag.load(Ordering::Acquire), 0);

            let (refreshed, new_version) = typ.lookup_ref_and_version_interned(name, vm);
            assert!(refreshed.is_some_and(|value| value.is(&replacement)));
            assert!(new_version > old_version);
        });
    }

    #[test]
    fn miri_test_type_cache_version_invalidation() {
        let context = Context::genesis();
        let cached: PyObjectRef = context.new_bytes(b"cached".to_vec()).into();
        let type_version = AtomicU32::new(1);
        let entry = TypeCacheEntry::new();
        cached.mark_cache_published();
        entry
            .value
            .store(cached.as_raw().cast_mut(), Ordering::Relaxed);
        entry.version.store(1, Ordering::Release);
        let sequence = entry.begin_read();
        assert_eq!(entry.matching_version(&type_version), Some(1));
        let ptr = entry.value.load(Ordering::Acquire);

        type_version.store(0, Ordering::SeqCst);
        assert_eq!(entry.matching_version(&type_version), None);
        assert!(entry.end_read(sequence));
        // The reader observed the old version before invalidation.
        let owned = unsafe { PyObject::try_to_owned_from_ptr(ptr) }.unwrap();
        assert!(owned.is(&cached));
    }

    #[cfg(feature = "threading")]
    #[test]
    fn concurrent_type_cache_reads_survive_version_only_invalidation() {
        use alloc::sync::Arc;
        use std::sync::Barrier;

        crate::Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let typ = PyType::new_simple_heap(
                "ConcurrentTypeCacheInvalidationTest",
                vm.ctx.types.object_type,
                &vm.ctx,
            )
            .unwrap();
            let name = vm.ctx.intern_str("cached_value");
            typ.set_attr(name, vm.ctx.new_int(10_000).into());
            assert!(typ.lookup_ref_and_version_interned(name, vm).0.is_some());

            let start = Arc::new(Barrier::new(2));
            let reader_start = start.clone();
            let reader_type = typ.clone();
            let reader = vm.start_thread(move |thread_vm| {
                thread_vm.allow_threads(|| reader_start.wait());
                for _ in 0..10_000 {
                    let value = reader_type
                        .lookup_ref_and_version_interned(name, thread_vm)
                        .0
                        .unwrap();
                    assert!(value.class().is(thread_vm.ctx.types.int_type));
                    thread_vm.check_signals().unwrap();
                }
            });

            vm.allow_threads(|| start.wait());
            for i in 10_001..=20_000 {
                // Use fresh objects so racing readers exercise reclamation.
                let value = vm.ctx.new_int(i).into();
                let old = PyType::with_type_lock(vm, || {
                    typ.modified_inner();
                    typ.attributes.insert(name, value)
                });
                drop(old);
                assert!(typ.lookup_ref_and_version_interned(name, vm).0.is_some());
                vm.check_signals().unwrap();
            }
            vm.allow_threads(|| reader.join()).unwrap();
        });
    }
}
