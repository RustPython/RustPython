use super::{
    PyAtomicRef,
    ext::{AsObject, PyRefExact, PyResult},
    payload::PyPayload,
};
use crate::object::traverse_object::PyObjVTable;
use crate::{
    builtins::{PyDictRef, PyTuple, PyTupleRef, PyType, PyTypeRef, type_::PyTypeTupleRef},
    common::{
        atomic::{Ordering, PyAtomic, Radium},
        linked_list::{Link, Pointers},
        lock::PyRwLock,
        refcount::RefCount,
    },
    vm::VirtualMachine,
};
use crate::{
    class::{PyClassDef, StaticType},
    object::traverse::{MaybeTraverse, Traverse, TraverseFn},
};

use alloc::fmt;

use core::{
    any::TypeId,
    borrow::Borrow,
    cell::UnsafeCell,
    marker::PhantomData,
    mem::ManuallyDrop,
    num::NonZeroUsize,
    ops::Deref,
    ptr::{self, NonNull},
};

// so, PyObjectRef is basically equivalent to `PyRc<Py<dyn PyObjectPayload>>`, except it's
// only one pointer in width rather than 2. We do that by manually creating a vtable, and putting
// a &'static reference to it inside the `PyRc` rather than adjacent to it, like trait objects do.
// This can lead to faster code since there's just less data to pass around, as well as because of
// some weird stuff with trait objects, alignment, and padding.
//
// So, every type has an alignment, which means that if you create a value of it it's location in
// memory has to be a multiple of it's alignment. e.g., a type with alignment 4 (like i32) could be
// at 0xb7befbc0, 0xb7befbc4, or 0xb7befbc8, but not 0xb7befbc2. If you have a struct and there are
// 2 fields whose sizes/alignments don't perfectly fit in with each other, e.g.:
// +-------------+-------------+---------------------------+
// |     u16     |      ?      |            i32            |
// | 0x00 | 0x01 | 0x02 | 0x03 | 0x04 | 0x05 | 0x06 | 0x07 |
// +-------------+-------------+---------------------------+
// There has to be padding in the space between the 2 fields. But, if that field is a trait object
// (like `dyn PyObjectPayload`) we don't *know* how much padding there is between the `payload`
// field and the previous field. So, Rust has to consult the vtable to know the exact offset of
// `payload` in `Py<dyn PyObjectPayload>`, which has a huge performance impact when *every
// single payload access* requires a vtable lookup. Thankfully, we're able to avoid that because of
// the way we use PyObjectRef, in that whenever we want to access the payload we (almost) always
// access it from a generic function. So, rather than doing
//
// - check vtable for payload offset
// - get offset in Py struct
// - call as_any() method of PyObjectPayload
// - call downcast_ref() method of Any
// we can just do
// - check vtable that typeid matches
// - pointer cast directly to *const Py<T>
//
// and at that point the compiler can know the offset of `payload` for us because **we've given it a
// concrete type to work with before we ever access the `payload` field**

/// A type to just represent "we've erased the type of this object, cast it before you use it"
#[derive(Debug)]
pub(super) struct Erased;

/// Trashcan mechanism to limit recursive deallocation depth (Py_TRASHCAN).
/// Without this, deeply nested structures (e.g. 200k-deep list) cause stack overflow
/// during deallocation because each level adds a stack frame.
mod trashcan {
    use core::cell::Cell;

    /// Maximum nesting depth for deallocation before deferring.
    /// CPython uses UNWIND_NO_NESTING = 50.
    const TRASHCAN_LIMIT: usize = 50;

    type DeallocFn = unsafe fn(*mut super::PyObject);
    type DeallocQueue = Vec<(*mut super::PyObject, DeallocFn)>;

    /// Per-thread trashcan state. Depth and deferral queue live in one
    /// thread-local so a single access reaches both fields (one `_tlv_get_addr`
    /// on platforms where thread-local access is a function call). Both fields
    /// are `Cell`-based so reentrant deallocation (nested `begin`/`end` triggered
    /// by draining deferred objects) never holds an outstanding borrow.
    struct Trashcan {
        depth: Cell<usize>,
        queue: Cell<DeallocQueue>,
    }

    thread_local! {
        static TRASHCAN: Trashcan = const {
            Trashcan {
                depth: Cell::new(0),
                queue: Cell::new(Vec::new()),
            }
        };
    }

    /// Try to begin deallocation. Returns true if we should proceed,
    /// false if the object was deferred (depth exceeded).
    #[inline]
    pub(super) unsafe fn begin(
        obj: *mut super::PyObject,
        dealloc: unsafe fn(*mut super::PyObject),
    ) -> bool {
        TRASHCAN.with(|t| {
            let depth = t.depth.get();
            if depth >= TRASHCAN_LIMIT {
                // Depth exceeded: defer this deallocation
                let mut queue = t.queue.take();
                queue.push((obj, dealloc));
                t.queue.set(queue);
                false
            } else {
                t.depth.set(depth + 1);
                true
            }
        })
    }

    /// End deallocation and process any deferred objects if at outermost level.
    #[inline]
    pub(super) unsafe fn end() {
        TRASHCAN.with(|t| {
            let depth = t.depth.get();
            debug_assert!(depth > 0, "trashcan::end called without matching begin");
            let depth = depth - 1;
            t.depth.set(depth);
            if depth != 0 {
                return;
            }
            // Process deferred deallocations iteratively. The queue is set back
            // before each `dealloc` call so a reentrant `begin` can push freely.
            loop {
                let next = {
                    let mut queue = t.queue.take();
                    let item = queue.pop();
                    t.queue.set(queue);
                    item
                };
                if let Some((obj, dealloc)) = next {
                    // A queued deallocator may defer more objects, but its
                    // end() must not start another drain.
                    t.depth.set(1);
                    let _draining = scopeguard::guard((), |()| t.depth.set(0));
                    unsafe { dealloc(obj) };
                } else {
                    break;
                }
            }
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        unsafe fn assert_guarded_dealloc(_: *mut super::super::PyObject) {
            assert!(TRASHCAN.with(|t| t.depth.get() > 0));
        }

        #[test]
        fn deferred_deallocations_remain_guarded() {
            // This callback never dereferences its opaque object pointer.
            let obj = core::ptr::null_mut();
            unsafe {
                for _ in 0..TRASHCAN_LIMIT {
                    assert!(begin(obj, assert_guarded_dealloc));
                }
                assert!(!begin(obj, assert_guarded_dealloc));
                for _ in 0..TRASHCAN_LIMIT {
                    end();
                }
            }
            TRASHCAN.with(|t| {
                assert_eq!(t.depth.get(), 0);
                assert!(t.queue.take().is_empty());
            });
        }
    }
}

/// Default dealloc: handles __del__, weakref clearing, tp_clear, and memory free.
/// Equivalent to subtype_dealloc.
pub(super) unsafe fn default_dealloc<T: PyPayload>(obj: *mut PyObject) {
    let obj_ref = unsafe { &*(obj as *const PyObject) };
    if let Err(()) = obj_ref.drop_slow_inner() {
        return; // resurrected by __del__
    }

    // Untracked payloads can still own recursive chains of references, such as
    // detached frames returned by sys._current_frames(). Guard traversable
    // payloads regardless of tracking, while keeping scalar deallocation cheap.
    let tracked = obj_ref.is_gc_tracked();
    let guarded = tracked || T::HAS_TRAVERSE;

    // Trashcan: limit recursive deallocation depth to prevent stack overflow
    if guarded && !unsafe { trashcan::begin(obj, default_dealloc::<T>) } {
        return; // deferred to queue
    }

    let vtable = obj_ref.0.vtable;

    // Untrack from GC BEFORE deallocation.
    // Must happen before memory is freed because intrusive list removal
    // reads the object's gc_pointers (prev/next).
    if tracked {
        let ptr = unsafe { NonNull::new_unchecked(obj) };
        unsafe {
            crate::gc_state::untrack_object(ptr);
        }
        // The tracked flag can still be set, if the interpreter that tracked
        // the object went away after its last reference did. The generation is
        // what says whether it is on a list.
        debug_assert_eq!(
            obj_ref.gc_generation(),
            crate::object::GC_UNTRACKED,
            "gc_generation not reset after untrack_object"
        );
    }

    // Extract child references to break circular refs (tp_clear), then drop
    // them. Some payloads (e.g. FrameObject) drop children in place inside clear_fn
    // instead of extracting them, so user code (`__del__`) may run here.
    let mut edges = Vec::new();
    if (T::CLEAR_ON_DEALLOC || T::HAS_FREELIST)
        && let Some(clear_fn) = vtable.clear
    {
        unsafe { clear_fn(obj, &mut edges) };
    }
    // Drop extracted child references - may trigger recursive destruction.
    if T::REVERSE_DEALLOC {
        edges.into_iter().rev().for_each(drop);
    } else {
        drop(edges);
    }

    // Try to store in freelist for reuse. This must happen AFTER clear_fn and
    // after the extracted-children drop: both can run user code (`__del__`)
    // that allocates, and `PyRef::new_ref` pops from the same thread-local
    // freelist. If the husk were already in the freelist, a reentrant
    // allocation could pop it and write a fresh payload into it while clear_fn
    // still holds a `&mut` borrow of that payload (aliasing UB). Pushing only
    // once no borrows into the payload can be live closes that window.
    // Only exact base types (not heaptype or structseq subtypes) go into the freelist.
    // Published objects (e.g. a tuple stored as a type attribute) must skip the
    // freelist: `PyRef::new_ref` would reuse the slot and overwrite the refcount
    // word with a non-atomic write, racing a reader's atomic try-incref. Route
    // them through `Py::dealloc` instead, whose QSBR hook defers the actual
    // memory free until readers can no longer observe it.
    let typ = obj_ref.class();
    let pushed = if T::HAS_FREELIST
        && typ.heaptype_ext.is_none()
        && core::ptr::eq(typ, T::class(crate::vm::Context::genesis()))
        && !obj_ref.0.ref_count.is_published()
    {
        if let Some(ext) = obj_ref.0.ext_ref() {
            if obj_ref
                .class()
                .slots
                .flags
                .has_feature(crate::types::PyTypeFlags::HAS_DICT)
            {
                drop(ext.dict.replace(None));
            }
            for slot in obj_ref.0.slot_cells() {
                drop(slot.store(None));
            }
        }
        unsafe { T::freelist_push(obj) }
    } else {
        false
    };

    if !pushed {
        // Deallocate the object memory (handles ObjExt prefix if present)
        unsafe { Py::dealloc(obj as *mut Py<T>) };
    }

    // Trashcan: decrement depth and process deferred objects at outermost level
    if guarded {
        unsafe { trashcan::end() };
    }
}

pub(super) unsafe fn freelist_dealloc<T: PyPayload>(obj: *mut PyObject) {
    let obj_ref = unsafe { &*(obj as *const PyObject) };
    let typ = obj_ref.class();
    let plain = core::ptr::eq(typ, T::class(crate::vm::Context::genesis()))
        && typ.slots.del.load().is_none()
        && !typ
            .slots
            .flags
            .has_feature(crate::types::PyTypeFlags::HAS_DICT)
        && !typ
            .slots
            .flags
            .has_feature(crate::types::PyTypeFlags::HAS_WEAKREF)
        && typ.slots.member_count == 0
        && !obj_ref.is_gc_tracked()
        && !obj_ref.0.ref_count.is_published();
    if plain && unsafe { T::freelist_push(obj) } {
        return;
    }
    unsafe { default_dealloc::<T>(obj) }
}

pub(super) unsafe fn debug_obj<T: PyPayload + core::fmt::Debug>(
    x: &PyObject,
    f: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    let x = unsafe { &*(x as *const PyObject as *const Py<T>) };
    write!(f, "[PyObject {:?}]", x.payload)
}

/// Call `try_trace` on payload
pub(super) unsafe fn try_traverse_obj<T: PyPayload>(x: &PyObject, tracer_fn: &mut TraverseFn<'_>) {
    let x = unsafe { &*(x as *const PyObject as *const Py<T>) };
    let payload = &x.payload;
    payload.try_traverse(tracer_fn)
}

/// Call `try_clear` on payload to extract child references (tp_clear)
pub(super) unsafe fn try_clear_obj<T: PyPayload>(x: *mut PyObject, out: &mut Vec<PyObjectRef>) {
    let x = unsafe { &mut *(x as *mut Py<T>) };
    x.payload.try_clear(out);
}

bitflags::bitflags! {
    /// GC bits for free-threading support (like ob_gc_bits in Py_GIL_DISABLED)
    /// These bits are stored in a separate atomic field for lock-free access.
    /// See Include/internal/pycore_gc.h
    #[derive(Copy, Clone, Debug, Default)]
    pub(crate) struct GcBits: u8 {
        /// Tracked by the GC
        const TRACKED = 1 << 0;
        /// tp_finalize was called (prevents __del__ from being called twice)
        const FINALIZED = 1 << 1;
        /// Object is unreachable (during GC collection)
        const UNREACHABLE = 1 << 2;
        /// Object is frozen (immutable)
        const FROZEN = 1 << 3;
        /// Memory the object references is shared between multiple threads
        /// and needs special handling when freeing due to possible in-flight lock-free reads
        const SHARED = 1 << 4;
        /// Memory of the object itself is shared between multiple threads
        /// Objects with this bit that are GC objects will automatically be delay-freed
        const SHARED_INLINE = 1 << 5;
        /// Use deferred reference counting
        const DEFERRED = 1 << 6;
        /// In the candidate set of the collection that is running, so its
        /// `gc_refs` is meaningful. `_PyGC_PREV_MASK_COLLECTING`.
        const COLLECTING = 1 << 7;
    }
}

/// GC generation constants
pub(crate) const GC_UNTRACKED: u8 = 0xFF;
pub(crate) const GC_PERMANENT: u8 = 3;
/// Width of the `gc_owner` tag, which names the lists of one interpreter.
///
/// Sized to the padding the header alignment already forces, so the tag costs
/// no space on either pointer width. A tag is reused once its interpreter is
/// gone, so it only has to tell apart the interpreters alive at once.
pub(crate) type GcOwner = u16;

/// `gc_owner` of an object that was never tracked, and so is on no list. No
/// interpreter has this tag.
pub(crate) const GC_NO_OWNER: GcOwner = 0;

/// `gc_refs` of an object a running collection has proved reachable. One past
/// the largest count [`PyObject::start_gc_refs`] stores, so no real count can
/// be taken for it.
pub(crate) const GC_REACHABLE: u32 = u32::MAX;

/// Link implementation for GC intrusive linked list tracking
pub(crate) struct GcLink;

// SAFETY: PyObject (Py<Erased>) is heap-allocated and pinned in memory
// once created. gc_pointers is at a fixed offset in Py.
unsafe impl Link for GcLink {
    type Handle = NonNull<PyObject>;
    type Target = PyObject;

    fn as_raw(handle: &NonNull<PyObject>) -> NonNull<PyObject> {
        *handle
    }

    unsafe fn from_raw(ptr: NonNull<PyObject>) -> NonNull<PyObject> {
        ptr
    }

    unsafe fn pointers(target: NonNull<PyObject>) -> NonNull<Pointers<PyObject>> {
        let inner_ptr = target.as_ptr() as *mut Py<Erased>;
        unsafe { NonNull::new_unchecked(&raw mut (*inner_ptr).gc_pointers) }
    }
}

/// Extension fields for objects that need dict or member slots.
/// Allocated as a prefix before Py when needed (prefix allocation pattern).
/// Access via `Py::ext_ref()` using negative offset from the object pointer.
///
/// align(8) ensures size_of::<ObjExt>() is always a multiple of 8,
/// so the offset from Layout::extend equals size_of::<ObjExt>() for any
/// Py<T> alignment (important on wasm32 where pointers are 4 bytes
/// but some payloads like PyWeak have align 8 due to i64 fields).
#[repr(C, align(8))]
pub(super) struct ObjExt {
    /// Always present. The dict cell is its first field, so
    /// `dict_member_offset` addresses that pointer. Null when the type has
    /// no dict slot.
    pub(super) dict: InstanceDict,
}

impl ObjExt {
    fn new(dict: Option<PyDictRef>, has_dict: bool, inline_values: bool) -> Self {
        Self {
            dict: if has_dict {
                InstanceDict::from_opt(dict, inline_values)
            } else {
                InstanceDict::from_opt(None, false)
            },
        }
    }
}

impl fmt::Debug for ObjExt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[ObjExt]")
    }
}

/// Precomputed offset constants for prefix allocation.
/// `ObjExt` and `WeakRefList` are align(8) and their sizes are multiples of 8,
/// so `Layout::extend` adds no padding between them. Slot cells are packed
/// immediately in front of `ObjExt`; any alignment padding is before the cells.
const EXT_OFFSET: usize = core::mem::size_of::<ObjExt>();

/// Byte offset of member cell `index` from the start of `Py`.
/// Cells live in front of the object, so the offset is negative.
///
/// `ObjExt` stays flush with `Py`. A subclass that adds `__weakref__`
/// puts that list in front of the cells, so this offset does not move.
pub(crate) fn slot_member_offset(index: usize) -> isize {
    // Cell 0 sits directly in front of ObjExt. Higher indexes extend further
    // forward, so a base class offset stays valid on a subclass with more slots.
    let cell = core::mem::size_of::<PyAtomicRef<Option<PyObject>>>();
    -((EXT_OFFSET + (index + 1) * cell) as isize)
}

fn slot_region_layout(member_count: usize) -> Option<core::alloc::Layout> {
    if member_count == 0 {
        return None;
    }
    let cell = core::mem::size_of::<PyAtomicRef<Option<PyObject>>>();
    let bytes = member_count * cell;
    let align = core::mem::align_of::<ObjExt>();
    // Padding goes in front of the cells so cell 0 stays flush with ObjExt.
    // On wasm32 a pointer is 4 bytes and ObjExt is align 8, so an odd count
    // would otherwise leave a gap where cell 0 is supposed to be.
    let pad = (align - bytes % align) % align;
    Some(core::alloc::Layout::from_size_align(pad + bytes, align).unwrap())
}
const WEAKREF_OFFSET: usize = core::mem::size_of::<WeakRefList>();

/// Distance from `Py` back to a `WeakRefList`.
/// Layout: `[WeakRefList?][slots?][ObjExt?][Py]`.
fn weakref_prefix_offset(has_ext: bool, member_count: usize) -> usize {
    let ext = if has_ext { EXT_OFFSET } else { 0 };
    let slots = slot_region_layout(member_count).map_or(0, |layout| layout.size());
    ext + slots + WEAKREF_OFFSET
}

const _: () =
    assert!(core::mem::size_of::<ObjExt>().is_multiple_of(core::mem::align_of::<ObjExt>()));
const _: () = assert!(core::mem::align_of::<ObjExt>() >= core::mem::align_of::<Py<()>>());
const _: () = assert!(
    core::mem::size_of::<WeakRefList>().is_multiple_of(core::mem::align_of::<WeakRefList>())
);
const _: () = assert!(core::mem::align_of::<WeakRefList>() >= core::mem::align_of::<Py<()>>());

/// This is an actual python object. It consists of a `typ` which is the
/// python class, and carries some rust payload optionally. This rust
/// payload can be a rust float or rust int in case of float and int objects.
#[repr(C)]
pub struct Py<T> {
    pub(super) ref_count: RefCount,
    pub(super) vtable: &'static PyObjVTable,
    /// GC bits for free-threading (like ob_gc_bits)
    pub(super) gc_bits: PyAtomic<u8>,
    /// GC generation index (0-2=gen, GC_PERMANENT=permanent, GC_UNTRACKED=not tracked).
    /// Uses PyAtomic for interior mutability (writes happen through &self under list locks).
    pub(super) gc_generation: PyAtomic<u8>,
    /// Whose lists this object is on, while `gc_generation` is not
    /// `GC_UNTRACKED`. Written by `track_object`; read to find those lists when
    /// untracking, where no interpreter is in scope.
    /// Sits in what would otherwise be padding, so it costs no space.
    pub(super) gc_owner: PyAtomic<GcOwner>,
    /// The count a running collection is working with: the strong count with
    /// the references held from inside the candidate set taken off, or
    /// [`GC_REACHABLE`] once the object has been proved reachable. Only
    /// meaningful while `gc_bits` has [`GcBits::COLLECTING`].
    pub(super) gc_refs: PyAtomic<u32>,
    /// Intrusive linked list pointers for GC generational tracking
    pub(super) gc_pointers: Pointers<PyObject>,

    pub(super) typ: PyAtomicRef<PyType>, // __class__ member

    pub(crate) payload: T,
}
pub const SIZEOF_PYOBJECT_HEAD: usize = core::mem::size_of::<Py<()>>();

/// Byte offset of the payload inside `Py<T>`.
#[must_use]
#[inline]
pub const fn payload_offset<T>() -> usize {
    core::mem::offset_of!(Py<T>, payload)
}

/// Byte offset of the instance-dict pointer from the start of `Py`.
///
/// The pointer is the first field of `ObjExt`, which sits immediately in front
/// of `Py`. The cell owns the dict.
#[must_use]
#[inline]
pub const fn dict_member_offset() -> isize {
    -(core::mem::size_of::<ObjExt>() as isize)
}

// ref_count, vtable, gc_pointers (two) and typ are one word each; the gc bits,
// generation, owner and refs take eight bytes between them. A 64-bit header had
// those eight as the padding its alignment forces, so they cost it nothing; a
// 32-bit header spends a word on them. Adding to that group is free only while
// this holds.
const _: () = assert!(SIZEOF_PYOBJECT_HEAD == 5 * core::mem::size_of::<usize>() + 8);

// `Py::drop_fields` names `payload` and `typ`; it is only complete while
// every other field stays trivially destructible.
const _: () = assert!(
    !core::mem::needs_drop::<RefCount>()
        && !core::mem::needs_drop::<&'static PyObjVTable>()
        && !core::mem::needs_drop::<PyAtomic<u8>>()
        && !core::mem::needs_drop::<PyAtomic<u32>>()
        && !core::mem::needs_drop::<PyAtomic<GcOwner>>()
        && !core::mem::needs_drop::<Pointers<PyObject>>()
);

impl<T> Py<T> {
    /// Read type flags and member_count via raw pointers to avoid Stacked Borrows
    /// violations during bootstrap, where type objects have self-referential typ pointers.
    #[inline(always)]
    fn read_type_flags(&self) -> (crate::types::PyTypeFlags, usize) {
        let typ_ptr = self.typ.load_raw();
        let slots = unsafe { core::ptr::addr_of!((*typ_ptr).payload.slots) };
        // SAFETY: `flags` is the live atomic word on this type object. `as_bits`
        // is the crate accessor for that word. The type object is live. This
        // load does not form a reference to the type object itself.
        let bits = unsafe {
            (*core::ptr::addr_of!((*slots).flags))
                .as_bits()
                .load(core::sync::atomic::Ordering::Acquire)
        };
        let member_count = unsafe { core::ptr::addr_of!((*slots).member_count).read() };
        (
            crate::types::PyTypeFlags::from_bits_truncate(bits),
            member_count,
        )
    }

    /// Access the ObjExt prefix at a negative offset from this Py.
    /// Returns None if this object was allocated without dict/slots.
    ///
    /// Layout: [WeakRefList?][slots?][ObjExt?][Py]
    /// `ObjExt` is always immediately in front of `Py`.
    #[inline(always)]
    pub(super) fn ext_ref(&self) -> Option<&ObjExt> {
        let (flags, member_count) = self.read_type_flags();
        let has_ext = flags.contains(&crate::types::PyTypeFlags::HAS_DICT) || member_count > 0;
        if !has_ext {
            return None;
        }
        let self_addr = (self as *const Self as *const u8).addr();
        let ext_ptr =
            core::ptr::with_exposed_provenance::<ObjExt>(self_addr.wrapping_sub(EXT_OFFSET));
        Some(unsafe { &*ext_ptr })
    }

    /// Member cells are the pointer array immediately before [`ObjExt`].
    /// Layout: `[WeakRefList?][PyAtomicRef<Option<PyObject>>; N][ObjExt?][Py]`.
    pub(super) fn slot_cells(&self) -> &[PyAtomicRef<Option<PyObject>>] {
        let Some(ext) = self.ext_ref() else {
            return &[];
        };
        let (_, member_count) = self.read_type_flags();
        if member_count == 0 {
            return &[];
        }
        let cell = core::mem::size_of::<PyAtomicRef<Option<PyObject>>>();
        // Index 0 is the cell adjacent to ObjExt; index i is i cells before it.
        let first = (ext as *const ObjExt)
            .addr()
            .wrapping_sub(member_count * cell);
        let ptr = core::ptr::with_exposed_provenance::<PyAtomicRef<Option<PyObject>>>(first);
        unsafe { core::slice::from_raw_parts(ptr, member_count) }
    }

    /// Access the WeakRefList prefix at a fixed negative offset from this Py.
    /// Returns None if the type does not support weakrefs.
    ///
    /// Layout: [WeakRefList?][slots?][ObjExt?][Py]
    /// The list sits in front of the slot cells so adding it on a subclass
    /// does not move inherited member offsets.
    #[inline(always)]
    pub(super) fn weakref_list_ref(&self) -> Option<&WeakRefList> {
        let (flags, member_count) = self.read_type_flags();
        if !flags.contains(&crate::types::PyTypeFlags::HAS_WEAKREF) {
            return None;
        }
        let has_ext = flags.contains(&crate::types::PyTypeFlags::HAS_DICT) || member_count > 0;
        let self_addr = (self as *const Self as *const u8).addr();
        let ptr = core::ptr::with_exposed_provenance::<WeakRefList>(
            self_addr.wrapping_sub(weakref_prefix_offset(has_ext, member_count)),
        );
        Some(unsafe { &*ptr })
    }
}

unsafe impl Traverse for PyObject {
    /// DO notice that call `trace` on `PyObject` means apply `tracer_fn` on `PyObject`'s children,
    /// not like call `trace` on `PyObjectRef` which apply `tracer_fn` on `PyObjectRef` itself
    fn traverse(&self, tracer_fn: &mut TraverseFn<'_>) {
        self.0.traverse(tracer_fn)
    }
}

// === Stripe lock for weakref list protection (WEAKREF_LIST_LOCK) ===
// Like CPython's _Py_LOCK_DONT_DETACH weakref stripes, these critical sections
// must not run Python, release Python references, or suspend an attached thread.
// Traversal visitors must not recursively acquire a weakref stripe.

#[cfg(feature = "threading")]
mod weakref_lock {
    use core::sync::atomic::{AtomicU8, Ordering};

    const NUM_WEAKREF_LOCKS: usize = 64;

    static LOCKS: [AtomicU8; NUM_WEAKREF_LOCKS] = [const { AtomicU8::new(0) }; NUM_WEAKREF_LOCKS];

    #[derive(Debug)]
    pub(super) struct WeakrefLock {
        lock: &'static AtomicU8,
    }

    pub(super) struct WeakrefLockGuard {
        lock: &'static AtomicU8,
    }

    impl Drop for WeakrefLockGuard {
        fn drop(&mut self) {
            self.lock.store(0, Ordering::Release);
        }
    }

    impl WeakrefLock {
        pub(super) fn lock(&self) -> WeakrefLockGuard {
            loop {
                if self
                    .lock
                    .compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
                {
                    return WeakrefLockGuard { lock: self.lock };
                }
                core::hint::spin_loop();
            }
        }
    }

    pub(super) fn select(addr: usize) -> WeakrefLock {
        WeakrefLock {
            lock: &LOCKS[(addr >> 4) % NUM_WEAKREF_LOCKS],
        }
    }

    pub(super) fn lock(addr: usize) -> WeakrefLockGuard {
        select(addr).lock()
    }

    /// Reset all weakref stripe locks after fork in child process.
    /// Locks held by parent threads would cause infinite spin in the child.
    #[cfg(all(unix, feature = "host_env"))]
    pub(crate) fn reset_all_after_fork() {
        for lock in &LOCKS {
            lock.store(0, Ordering::Release);
        }
    }
}

#[cfg(not(feature = "threading"))]
mod weakref_lock {
    #[derive(Debug)]
    pub(super) struct WeakrefLock;

    pub(super) struct WeakrefLockGuard;

    impl Drop for WeakrefLockGuard {
        fn drop(&mut self) {}
    }

    impl WeakrefLock {
        pub(super) fn lock(&self) -> WeakrefLockGuard {
            WeakrefLockGuard
        }
    }

    pub(super) fn select(_addr: usize) -> WeakrefLock {
        WeakrefLock
    }

    pub(super) fn lock(addr: usize) -> WeakrefLockGuard {
        select(addr).lock()
    }
}

/// Reset weakref stripe locks after fork. Must be called before any
/// Python code runs in the child process.
#[cfg(all(unix, feature = "threading", feature = "host_env"))]
pub(crate) fn reset_weakref_locks_after_fork() {
    weakref_lock::reset_all_after_fork();
}

// === WeakRefList: inline on every object (tp_weaklist) ===

#[repr(C)]
pub(crate) struct WeakRefList {
    /// Head of the intrusive doubly-linked list of weakrefs.
    head: PyAtomic<*mut Py<PyWeak>>,
    /// Cached generic weakref (no callback, exact weakref type).
    /// Matches try_reuse_basic_ref in weakrefobject.c.
    generic: PyAtomic<*mut Py<PyWeak>>,
}

impl fmt::Debug for WeakRefList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WeakRefList").finish_non_exhaustive()
    }
}

/// Unlink a node from the weakref list. Must be called under stripe lock.
///
/// # Safety
/// `node` must be a valid pointer to a node currently in the list owned by `wrl`.
unsafe fn unlink_weakref(wrl: &WeakRefList, node: NonNull<Py<PyWeak>>) {
    unsafe {
        let mut ptrs = WeakLink::pointers(node);
        let prev = ptrs.as_ref().get_prev();
        let next = ptrs.as_ref().get_next();

        if let Some(prev) = prev {
            WeakLink::pointers(prev).as_mut().set_next(next);
        } else {
            // node is the head
            wrl.head.store(
                next.map_or(ptr::null_mut(), |p| p.as_ptr()),
                Ordering::Relaxed,
            );
        }
        if let Some(next) = next {
            WeakLink::pointers(next).as_mut().set_prev(prev);
        }

        ptrs.as_mut().set_prev(None);
        ptrs.as_mut().set_next(None);
    }
}

// try_reuse_basic_ref
unsafe fn try_reuse_weakref(ptr: *mut Py<PyWeak>) -> Option<PyRef<PyWeak>> {
    if ptr.is_null() {
        return None;
    }
    let node = unsafe { &*ptr };
    node.ref_count
        .safe_inc()
        .then(|| unsafe { PyRef::<PyWeak>::from_raw(ptr) })
}

impl WeakRefList {
    pub(super) fn new() -> Self {
        Self {
            head: Radium::new(ptr::null_mut()),
            generic: Radium::new(ptr::null_mut()),
        }
    }

    /// get_or_create_weakref
    pub(crate) fn add(
        &self,
        obj: &PyObject,
        cls: PyTypeRef,
        cls_is_weakref: bool,
        cls_is_weakproxy: bool,
        callback: Option<PyObjectRef>,
        dict: Option<PyDictRef>,
    ) -> PyRef<PyWeak> {
        let is_generic = cls_is_weakref && callback.is_none();
        let is_generic_proxy = cls_is_weakproxy && callback.is_none();

        // Try reuse under lock first (fast path, no allocation)
        {
            let _lock = weakref_lock::lock(obj as *const PyObject as usize);
            let existing = if is_generic {
                unsafe { try_reuse_weakref(self.generic.load(Ordering::Relaxed)) }
            } else if is_generic_proxy {
                unsafe { try_reuse_weakref(self.find_generic_proxy_ptr()) }
            } else {
                None
            };
            if let Some(existing) = existing {
                return existing;
            }
        }

        // Allocate untracked: gc.get_objects() must not expose this node
        // before its referent is published. Tracking below can trigger GC,
        // so it must also happen outside the stripe lock.
        let weak_payload = PyWeak {
            pointers: Pointers::new(),
            wr_object: Radium::new(ptr::null_mut()),
            list: NonNull::from(self),
            weakrefs_lock: weakref_lock::select(obj as *const PyObject as usize),
            callback: UnsafeCell::new(callback),
            hash: Radium::new(crate::common::hash::SENTINEL),
        };
        // SAFETY: the callers pass a class whose payload is PyWeak: the
        // reference and proxy types, or a subclass that weakref.__new__ got.
        let weak = unsafe { PyRef::new_ref(weak_payload, cls, dict) };

        // Re-acquire lock for linked list insertion
        let _lock = weakref_lock::lock(obj as *const PyObject as usize);

        // Re-check: another thread may have inserted a generic ref/proxy
        // while we were allocating outside the lock. If so, reuse it and
        // drop ours.
        let existing = if is_generic {
            unsafe { try_reuse_weakref(self.generic.load(Ordering::Relaxed)) }
        } else if is_generic_proxy {
            unsafe { try_reuse_weakref(self.find_generic_proxy_ptr()) }
        } else {
            None
        };
        if let Some(existing) = existing {
            // Nullify wr_object so clear_ref won't unlink an
            // un-inserted node (which would corrupt the list head).
            weak.wr_object.store(ptr::null_mut(), Ordering::Relaxed);
            return existing;
        }

        // Insert into linked list under stripe lock
        // (insert_weakref: generic ref at head, generic proxy right after it)
        let node_ptr = NonNull::from(&*weak);
        let after = if is_generic {
            None
        } else if is_generic_proxy {
            NonNull::new(self.generic.load(Ordering::Relaxed))
        } else {
            NonNull::new(self.find_generic_proxy_ptr())
                .or_else(|| NonNull::new(self.generic.load(Ordering::Relaxed)))
        };
        match after {
            Some(after) => unsafe { self.insert_after(after, node_ptr) },
            None => unsafe { self.insert_at_head(node_ptr) },
        }
        if is_generic {
            self.generic.store(node_ptr.as_ptr(), Ordering::Relaxed);
        }
        // Only linked nodes may advertise a referent: an allocation unwind
        // must never try to unlink an unpublished node.
        weak.wr_object
            .store(obj as *const PyObject as *mut PyObject, Ordering::Release);

        drop(_lock);
        // SAFETY: this fresh allocation opted out of automatic tracking.
        // Our strong reference keeps it alive, and it cannot enter a GC
        // candidate list before tracking, so its gc_bits are still zero.
        unsafe { crate::gc_state::track_new_object(NonNull::from(weak.as_object())) };

        weak
    }

    unsafe fn insert_at_head(&self, node_ptr: NonNull<Py<PyWeak>>) {
        unsafe {
            let mut ptrs = WeakLink::pointers(node_ptr);
            let old_head = self.head.load(Ordering::Relaxed);
            ptrs.as_mut().set_next(NonNull::new(old_head));
            ptrs.as_mut().set_prev(None);
            if let Some(old_head) = NonNull::new(old_head) {
                WeakLink::pointers(old_head)
                    .as_mut()
                    .set_prev(Some(node_ptr));
            }
            self.head.store(node_ptr.as_ptr(), Ordering::Relaxed);
        }
    }

    unsafe fn insert_after(&self, after: NonNull<Py<PyWeak>>, node_ptr: NonNull<Py<PyWeak>>) {
        unsafe {
            let mut ptrs = WeakLink::pointers(node_ptr);
            let after_next = WeakLink::pointers(after).as_ref().get_next();
            ptrs.as_mut().set_prev(Some(after));
            ptrs.as_mut().set_next(after_next);
            WeakLink::pointers(after).as_mut().set_next(Some(node_ptr));
            if let Some(next) = after_next {
                WeakLink::pointers(next).as_mut().set_prev(Some(node_ptr));
            }
        }
    }

    // get_basic_refs
    fn find_generic_proxy_ptr(&self) -> *mut Py<PyWeak> {
        let generic_ptr = self.generic.load(Ordering::Relaxed);
        let candidate_ptr = if let Some(generic_node) = NonNull::new(generic_ptr) {
            unsafe { WeakLink::pointers(generic_node).as_ref().get_next() }
                .map_or(ptr::null_mut(), |n| n.as_ptr())
        } else {
            self.head.load(Ordering::Relaxed)
        };
        match NonNull::new(candidate_ptr) {
            Some(candidate) => {
                let node = unsafe { candidate.as_ref() };
                // SAFETY: the referent stripe is held by the caller.
                let has_callback = unsafe { &*node.payload.callback.get() }.is_some();
                let node_cls = node.class();
                // PyWeakref_CheckProxy: the basic-proxy slot is reserved for
                // the canonical proxy type; subclasses and callback-less ref
                // subclasses must not be mistaken for it.
                let is_proxy = node_cls.is(crate::builtins::PyWeakProxy::static_type())
                    || node_cls.is(crate::builtins::PyWeakCallableProxy::static_type());
                if has_callback || !is_proxy {
                    ptr::null_mut()
                } else {
                    candidate_ptr
                }
            }
            None => ptr::null_mut(),
        }
    }

    /// Clear all weakrefs and call their callbacks.
    /// Called when the owner object is being dropped.
    // PyObject_ClearWeakRefs
    fn clear(&self, obj: &PyObject) {
        // Owners precede the guard so unwinding also drops them after unlock.
        let mut callbacks: Vec<(PyRef<PyWeak>, Option<PyObjectRef>)> = Vec::new();
        let _lock = weakref_lock::lock(obj as *const PyObject as usize);
        self.generic.store(ptr::null_mut(), Ordering::Relaxed);
        let mut current = NonNull::new(self.head.load(Ordering::Relaxed));
        while let Some(node) = current {
            let next = unsafe { WeakLink::pointers(node).as_ref().get_next() };
            let wr = unsafe { node.as_ref() };
            // Reserve before acquiring a Python owner; push cannot then unwind.
            callbacks.reserve(1);
            if wr.ref_count.safe_inc() {
                let owner = unsafe { PyRef::<PyWeak>::from_raw(wr as *const Py<PyWeak>) };
                callbacks.push((owner, None));
                // Keep the owner in the outer batch before taking its callback.
                let entry = callbacks.last_mut().unwrap();
                // SAFETY: the referent stripe protects the callback as well.
                entry.1 = unsafe { &mut *wr.payload.callback.get() }.take();
            }
            unsafe { unlink_weakref(self, node) };
            // Publish death only after unlinking, while the original stripe
            // still protects this node from a concurrent deallocator.
            wr.payload
                .wr_object
                .store(ptr::null_mut(), Ordering::Release);
            current = next;
        }
        drop(_lock);
        for (wr, callback) in callbacks {
            if let Some(cb) = callback {
                crate::vm::thread::with_vm(&cb, |vm| {
                    let _raised = vm.preserve_raised_exception();
                    if let Err(e) = cb.call((wr.clone(),), vm) {
                        vm.run_unraisable(e, Some("weakref callback".to_owned()), cb.clone());
                    }
                });
            }
        }
    }

    /// Clear callback-bearing weakrefs before finalizers. Retain callback
    /// ownership on each weakref until its later tp_clear or deallocation.
    fn clear_for_gc_collect_callbacks(
        &self,
        obj: &PyObject,
        is_unreachable: &impl Fn(&PyObject) -> bool,
    ) -> Vec<(PyRef<PyWeak>, PyObjectRef)> {
        let mut owners: Vec<PyRef<PyWeak>> = Vec::new();
        let mut callbacks = Vec::new();
        let _lock = weakref_lock::lock(obj as *const PyObject as usize);
        let mut current = NonNull::new(self.head.load(Ordering::Relaxed));
        while let Some(node) = current {
            let next = unsafe { WeakLink::pointers(node).as_ref().get_next() };
            let wr = unsafe { node.as_ref() };
            // SAFETY: the referent stripe protects this borrowed callback.
            let callback = unsafe { &*wr.payload.callback.get() };
            if callback.is_some() {
                owners.reserve(1);
                callbacks.reserve(1);
                if !is_unreachable(wr.as_object()) && wr.ref_count.safe_inc() {
                    let owner = unsafe { PyRef::<PyWeak>::from_raw(wr as *const Py<PyWeak>) };
                    owners.push(owner);
                    let callback = callback.clone();
                    if let Some(callback) = callback {
                        callbacks.push((owners.last().unwrap().clone(), callback));
                    }
                }
                unsafe { unlink_weakref(self, node) };
                // No node access after publishing null without a strong pin.
                wr.payload
                    .wr_object
                    .store(ptr::null_mut(), Ordering::Release);
            }
            current = next;
        }
        callbacks
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.head.load(Ordering::Acquire).is_null()
    }

    /// Unlink remaining weakrefs without invoking or releasing callbacks.
    /// Use the referent's stripe even for a per-interpreter static type list.
    pub(crate) fn clear_refs_no_callbacks(&self, obj: &PyObject) {
        let _lock = weakref_lock::lock(obj as *const PyObject as usize);
        self.generic.store(ptr::null_mut(), Ordering::Relaxed);
        let mut current = NonNull::new(self.head.load(Ordering::Relaxed));
        while let Some(node) = current {
            let next = unsafe { WeakLink::pointers(node).as_ref().get_next() };
            let wr = unsafe { node.as_ref() };
            unsafe { unlink_weakref(self, node) };
            // Publishing null is the final access to this unpinned node.
            wr.payload
                .wr_object
                .store(ptr::null_mut(), Ordering::Release);
            current = next;
        }
    }

    fn count(&self, obj: &PyObject) -> usize {
        let _lock = weakref_lock::lock(obj as *const PyObject as usize);
        let mut count = 0usize;
        let mut current = NonNull::new(self.head.load(Ordering::Relaxed));
        while let Some(node) = current {
            if unsafe { node.as_ref() }.ref_count.get() > 0 {
                count += 1;
            }
            current = unsafe { WeakLink::pointers(node).as_ref().get_next() };
        }
        count
    }

    fn get_weak_references(&self, obj: &PyObject) -> Vec<PyRef<PyWeak>> {
        let mut v = Vec::new();
        let _lock = weakref_lock::lock(obj as *const PyObject as usize);
        let mut current = NonNull::new(self.head.load(Ordering::Relaxed));
        while let Some(node) = current {
            let wr = unsafe { node.as_ref() };
            v.reserve(1);
            if wr.ref_count.safe_inc() {
                v.push(unsafe { PyRef::<PyWeak>::from_raw(wr as *const Py<PyWeak>) });
            }
            current = unsafe { WeakLink::pointers(node).as_ref().get_next() };
        }
        v
    }
}

impl Default for WeakRefList {
    fn default() -> Self {
        Self::new()
    }
}

struct WeakLink;
unsafe impl Link for WeakLink {
    type Handle = PyRef<PyWeak>;

    type Target = Py<PyWeak>;

    #[inline(always)]
    fn as_raw(handle: &PyRef<PyWeak>) -> NonNull<Self::Target> {
        NonNull::from(&**handle)
    }

    #[inline(always)]
    unsafe fn from_raw(ptr: NonNull<Self::Target>) -> Self::Handle {
        unsafe { PyRef::<PyWeak>::from_raw(ptr.as_ptr()) }
    }

    #[inline(always)]
    unsafe fn pointers(target: NonNull<Self::Target>) -> NonNull<Pointers<Self::Target>> {
        // SAFETY: requirements forwarded from caller
        unsafe { NonNull::new_unchecked(&raw mut (*target.as_ptr()).payload.pointers) }
    }
}

// PyWeakReference: each weakref holds a direct pointer to its referent.
#[pyclass(name = "ReferenceType", module = "weakref", traverse = "manual")]
#[derive(Debug)]
pub struct PyWeak {
    pointers: Pointers<Py<Self>>,
    /// Direct pointer to the referent object, null when dead.
    /// Equivalent to wr_object in PyWeakReference.
    wr_object: PyAtomic<*mut PyObject>,
    /// List this node was inserted into: the referent header, or
    /// `&slot.weaklist` for a static type. Drop may run with a different
    /// current interpreter, or none, so unlinking must not re-look up the
    /// list from the referent.
    list: NonNull<WeakRefList>,
    /// Handle to the original static referent stripe, like CPython's
    /// weakrefs_lock. The same stripe protects the callback even after
    /// wr_object becomes null and the referent is freed.
    weakrefs_lock: weakref_lock::WeakrefLock,
    /// Owned callback edge, protected by the original referent stripe.
    /// GC can retain this edge after unlinking the weakref.
    callback: UnsafeCell<Option<PyObjectRef>>,
    pub(crate) hash: PyAtomic<crate::common::hash::PyHash>,
}

cfg_select! {
    feature = "threading" => {
        // SAFETY: mutable callback and list access is serialized by the
        // original referent stripe; referent and hash reads are atomic.
        unsafe impl Send for PyWeak {}
        unsafe impl Sync for PyWeak {}
    }
    _ => {}
}

impl PyWeak {
    /// _PyWeakref_GET_REF: attempt to upgrade the weakref to a strong reference.
    pub(crate) fn upgrade(&self) -> Option<PyObjectRef> {
        let obj_ptr = self.wr_object.load(Ordering::Acquire);
        if obj_ptr.is_null() {
            return None;
        }

        let _lock = weakref_lock::lock(obj_ptr as usize);

        // Double-check under lock (clear may have run between our check and lock)
        let obj_ptr = self.wr_object.load(Ordering::Relaxed);
        if obj_ptr.is_null() {
            return None;
        }

        unsafe {
            if !(*obj_ptr).0.ref_count.safe_inc() {
                return None;
            }
            Some(PyObjectRef::from_raw(NonNull::new_unchecked(obj_ptr)))
        }
    }

    pub(crate) fn is_dead(&self) -> bool {
        self.wr_object.load(Ordering::Acquire).is_null()
    }

    /// Get the owned callback, which GC can retain after clearing the referent.
    pub(crate) fn get_callback(&self) -> Option<PyObjectRef> {
        let _lock = self.weakrefs_lock.lock();
        // SAFETY: the original referent stripe protects the callback.
        unsafe { &*self.callback.get() }.clone()
    }

    /// Unlink and steal the callback under the original referent stripe.
    /// Return ownership so callers release it only after unlocking.
    fn clear(&self) -> Option<PyObjectRef> {
        let _lock = self.weakrefs_lock.lock();
        // SAFETY: the original referent stripe protects both fields, including
        // callbacks retained by GC after the weakref was already unlinked.
        unsafe {
            self.clear_ref_lock_held();
            (&mut *self.callback.get()).take()
        }
    }

    /// _PyWeakref_ClearRef: unlink without releasing the callback.
    fn clear_ref(&self) {
        let _lock = self.weakrefs_lock.lock();
        // SAFETY: the original referent stripe is held.
        unsafe { self.clear_ref_lock_held() };
    }

    /// Unlink without releasing the callback.
    ///
    /// # Safety
    /// The original referent stripe must be held.
    unsafe fn clear_ref_lock_held(&self) {
        let obj_ptr = self.wr_object.load(Ordering::Relaxed);
        if obj_ptr.is_null() {
            return;
        }

        let wrl = unsafe { self.list.as_ref() };

        // Compute our Py<PyWeak> node pointer from payload address
        let node_ptr = unsafe { NonNull::new_unchecked(Py::from_payload_ptr(self).cast_mut()) };

        // Unlink from list
        unsafe { unlink_weakref(wrl, node_ptr) };

        // Update generic cache if this was it
        if wrl.generic.load(Ordering::Relaxed) == node_ptr.as_ptr() {
            wrl.generic.store(ptr::null_mut(), Ordering::Relaxed);
        }

        // Mark as dead
        self.wr_object.store(ptr::null_mut(), Ordering::Relaxed);
    }
}

// SAFETY: the callback is the only owned Python edge; wr_object is borrowed.
unsafe impl Traverse for PyWeak {
    fn traverse(&self, tracer_fn: &mut TraverseFn<'_>) {
        // Stripe critical sections never suspend or run Python, so a stopped
        // thread cannot own this lock. Also synchronize gc.get_referents(),
        // which traverses while other threads are running.
        let _lock = self.weakrefs_lock.lock();
        // SAFETY: the original referent stripe protects the callback.
        unsafe { &*self.callback.get() }.traverse(tracer_fn);
    }

    fn clear(&mut self, out: &mut Vec<PyObjectRef>) {
        let callback = Self::clear(self);
        if let Some(callback) = callback {
            out.push(callback);
        }
    }
}

impl Drop for PyWeak {
    #[inline(always)]
    fn drop(&mut self) {
        // we do NOT have actual exclusive access!
        let me: &Self = self;
        drop(me.clear());
    }
}

impl Py<PyWeak> {
    #[inline(always)]
    pub fn upgrade(&self) -> Option<PyObjectRef> {
        PyWeak::upgrade(self)
    }
}

/// SHARED_KEYS_MAX_SIZE: beyond this many keys, inline values are
/// converted to a regular heap dict.
pub(crate) const SHARED_KEYS_MAX_SIZE: usize = 30;

#[derive(Debug)]
#[repr(C)]
pub(crate) struct InstanceDict {
    /// Owned dict pointer. First field so `dict_member_offset` addresses it.
    /// Null when this object has no dict.
    pub(crate) dict: PyAtomicRef<Option<crate::builtins::PyDict>>,
    /// Separate from the pointer: shared-key inline values are valid only
    /// while this stays true. Replacing the dict does not change it.
    inline_values_valid: PyAtomic<bool>,
}

const _: () = assert!(core::mem::offset_of!(InstanceDict, dict) == 0);
const _: () = assert!(core::mem::offset_of!(ObjExt, dict) == 0);

impl From<PyDictRef> for InstanceDict {
    #[inline(always)]
    fn from(d: PyDictRef) -> Self {
        Self::new(d)
    }
}

impl InstanceDict {
    #[inline]
    pub(crate) fn new(d: PyDictRef) -> Self {
        Self::from_opt(Some(d), false)
    }

    #[inline]
    pub(crate) fn from_opt(d: Option<PyDictRef>, inline_values: bool) -> Self {
        Self {
            dict: PyAtomicRef::from(d),
            inline_values_valid: Radium::new(inline_values),
        }
    }

    #[inline]
    pub(crate) fn inline_values_valid(&self) -> bool {
        self.inline_values_valid.load(Ordering::Relaxed)
    }

    #[inline]
    pub(crate) fn invalidate_inline_values(&self) {
        self.inline_values_valid.store(false, Ordering::Relaxed);
    }

    pub(crate) fn maybe_materialize_inline_values(&self) {
        if !self.inline_values_valid() {
            return;
        }
        let overflow = self.with(|d| d.is_some_and(|d| d.__len__() > SHARED_KEYS_MAX_SIZE));
        if overflow {
            self.invalidate_inline_values();
        }
    }

    #[inline]
    pub(crate) fn get(&self) -> Option<PyDictRef> {
        self.dict.load_owned()
    }

    /// Run `f` on the current dict.
    ///
    /// The dict is held by a strong reference for the call, so a concurrent
    /// replace cannot free it. `f` must not re-enter `get_or_insert` on this
    /// cell.
    #[inline]
    pub(crate) fn with<R>(&self, f: impl FnOnce(Option<&Py<crate::builtins::PyDict>>) -> R) -> R {
        let owned = self.get();
        f(owned.as_deref())
    }

    #[inline]
    pub(crate) fn set(&self, d: Option<PyDictRef>) {
        self.replace(d);
    }

    #[inline]
    pub(crate) fn replace(&self, d: Option<PyDictRef>) -> Option<PyDictRef> {
        self.dict.store(d)
    }

    pub(crate) fn get_or_insert(&self, vm: &VirtualMachine) -> PyDictRef {
        loop {
            if let Some(existing) = self.get() {
                return existing;
            }
            let dict = vm.ctx.new_dict();
            match self.dict.compare_exchange_empty(dict.clone()) {
                Ok(()) => return dict,
                Err(_rejected) => {}
            }
        }
    }
}

impl<T: PyPayload> Py<T> {
    /// Run the destructors of the fields that have one, payload first.
    ///
    /// Declaration order would drop `typ` first, and `PyAtomicRef::drop`
    /// leaves it null. A weakref payload is still linked into the list of the
    /// object it points at until its own `Drop` unlinks it, and a thread
    /// walking that list reads the class off every node it passes, so the
    /// class has to outlive the payload.
    unsafe fn drop_fields(ptr: *mut Self) {
        unsafe {
            core::ptr::drop_in_place(&raw mut (*ptr).payload);
            core::ptr::drop_in_place(&raw mut (*ptr).typ);
        }
    }

    /// The layout of an object without a prefix that has `size` bytes behind it,
    /// or `None` if that is more than an allocation can have.
    #[inline(always)]
    fn trailing_layout(size: usize) -> Option<core::alloc::Layout> {
        core::alloc::Layout::from_size_align(
            core::mem::size_of::<Self>().checked_add(size)?,
            core::mem::align_of::<Self>(),
        )
        .ok()
    }

    /// Deallocate a Py, handling optional prefix(es).
    /// Layout: `[WeakRefList?][PyAtomicRef<Option<PyObject>>; N][ObjExt?][Py<T>]`
    ///
    /// # Safety
    /// `ptr` must be a valid pointer from `Py::new` and must not be used after this call.
    unsafe fn dealloc(ptr: *mut Self) {
        unsafe {
            let (flags, member_count) = (*ptr).read_type_flags();
            let has_ext = flags.contains(&crate::types::PyTypeFlags::HAS_DICT) || member_count > 0;
            let has_weakref = flags.contains(&crate::types::PyTypeFlags::HAS_WEAKREF);
            // Objects published to lock-free caches keep their memory mapped
            // until a QSBR grace period passes; destructors still run now.
            let published = (*ptr).ref_count.is_published();

            if has_ext || has_weakref {
                // Reconstruct the same layout used in new()
                let mut layout = core::alloc::Layout::from_size_align(0, 1).unwrap();

                if has_weakref {
                    layout = layout
                        .extend(core::alloc::Layout::new::<WeakRefList>())
                        .unwrap()
                        .0;
                }
                if let Some(region) = slot_region_layout(member_count) {
                    layout = layout.extend(region).unwrap().0;
                }
                if has_ext {
                    layout = layout
                        .extend(core::alloc::Layout::new::<ObjExt>())
                        .unwrap()
                        .0;
                }
                let (combined, inner_offset) =
                    layout.extend(core::alloc::Layout::new::<Self>()).unwrap();
                let combined = combined.pad_to_align();

                let alloc_ptr = (ptr as *mut u8).sub(inner_offset);

                Self::drop_fields(ptr);

                // Drop member cells, then ObjExt. WeakRefList is in front of the cells.
                let mut cursor = alloc_ptr;
                if has_weakref {
                    cursor = cursor.add(core::mem::size_of::<WeakRefList>());
                }
                if let Some(region) = slot_region_layout(member_count) {
                    let cell = core::mem::size_of::<PyAtomicRef<Option<PyObject>>>();
                    let first = cursor.add(region.size() - member_count * cell);
                    let cells = first.cast::<PyAtomicRef<Option<PyObject>>>();
                    for i in 0..member_count {
                        core::ptr::drop_in_place(cells.add(i));
                    }
                    cursor = cursor.add(region.size());
                }
                if has_ext {
                    core::ptr::drop_in_place(cursor.cast::<ObjExt>());
                }
                // WeakRefList has no Drop (just raw pointers), no drop_in_place needed

                if published {
                    crate::object::qsbr::free_delayed(alloc_ptr, combined);
                } else {
                    alloc::alloc::dealloc(alloc_ptr, combined);
                }
            } else if T::HAS_TRAILING_DATA && (*ptr).payload.trailing_size() != 0 {
                let layout =
                    Self::trailing_layout((*ptr).payload.trailing_size()).unwrap_unchecked();
                Self::drop_fields(ptr);
                if published {
                    crate::object::qsbr::free_delayed(ptr as *mut u8, layout);
                } else {
                    alloc::alloc::dealloc(ptr as *mut u8, layout);
                }
            } else if published {
                let layout = core::alloc::Layout::new::<Self>();
                Self::drop_fields(ptr);
                crate::object::qsbr::free_delayed(ptr as *mut u8, layout);
            } else {
                Self::drop_fields(ptr);
                // The fields are gone; the box is only here to free the memory
                // the matching `Box::new` in `new` allocated.
                drop(Box::from_raw(ptr.cast::<core::mem::MaybeUninit<Self>>()));
            }
        }
    }
}

/// An object that is not complete yet: the memory for it and for the data
/// behind it, which grows as the data is written.
///
/// CPython writes a new string into the object that `PyUnicode_New()` made, and
/// `_PyUnicode_ResizeCompact()` changes its size. A Rust reference must not
/// point at an incomplete object, so the header and the payload are only
/// written by [`Self::finish`].
pub(crate) struct ObjectBuilder<T> {
    ptr: NonNull<u8>,
    /// How many bytes fit behind the object, and how many of them are written.
    /// There is no allocation yet if none fit.
    capacity: usize,
    len: usize,
    marker: PhantomData<T>,
}

impl<T: PyPayload + fmt::Debug> ObjectBuilder<T> {
    const HEAD: usize = core::mem::size_of::<Py<T>>();

    /// Nothing is allocated before there is data, or before the object is
    /// finished.
    pub(crate) const fn new() -> Self {
        Self {
            ptr: NonNull::dangling(),
            capacity: 0,
            len: 0,
            marker: PhantomData,
        }
    }

    /// # Panics
    /// If `capacity` is more than an allocation can have. Aborts when there is
    /// no memory.
    #[inline]
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self::try_with_capacity(capacity).unwrap_or_else(|| Self::handle_error(capacity))
    }

    #[inline]
    pub(crate) fn try_with_capacity(capacity: usize) -> Option<Self> {
        let mut object = Self::new();
        if capacity != 0 {
            object.resize(capacity)?;
        }
        Some(object)
    }

    #[cold]
    #[inline(never)]
    fn handle_error(capacity: usize) -> ! {
        let layout = Py::<T>::trailing_layout(capacity).expect("capacity overflow");
        alloc::alloc::handle_alloc_error(layout)
    }

    /// The place of the data, which is dangling as long as none fits.
    #[inline(always)]
    fn data(&self) -> NonNull<u8> {
        let data = self.ptr.as_ptr().wrapping_add(Self::HEAD);
        // SAFETY: this is in the allocation, or a small number of bytes from
        // the address that `NonNull::dangling` has.
        unsafe { NonNull::new_unchecked(data) }
    }

    pub(crate) const fn len(&self) -> usize {
        self.len
    }

    #[inline(always)]
    pub(crate) fn as_slice(&self) -> &[u8] {
        // SAFETY: `len` bytes are written.
        unsafe { core::slice::from_raw_parts(self.data().as_ptr(), self.len) }
    }

    #[inline(always)]
    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `len` bytes are written.
        unsafe { core::slice::from_raw_parts_mut(self.data().as_ptr(), self.len) }
    }

    /// Change the capacity, which must not be less than the length.
    fn resize(&mut self, capacity: usize) -> Option<()> {
        debug_assert!(self.len <= capacity);
        let new = Py::<T>::trailing_layout(capacity)?;
        // SAFETY: a layout has the size of `Py<T>` at least, and `old` is the
        // one that `ptr` was allocated with.
        let ptr = unsafe {
            if self.capacity == 0 {
                alloc::alloc::alloc(new)
            } else {
                let old = Py::<T>::trailing_layout(self.capacity)?;
                alloc::alloc::realloc(self.ptr.as_ptr(), old, new.size())
            }
        };
        self.ptr = NonNull::new(ptr)?;
        self.capacity = capacity;
        Some(())
    }

    /// Make room for `additional` more bytes and, like `_PyUnicodeWriter`, for
    /// a quarter more than that, so that writing piece by piece is linear. The
    /// first few small pieces share an allocation.
    #[inline]
    pub(crate) fn try_reserve(&mut self, additional: usize) -> Option<()> {
        if additional > self.capacity - self.len {
            self.try_grow(additional)
        } else {
            Some(())
        }
    }

    #[inline(never)]
    fn try_grow(&mut self, additional: usize) -> Option<()> {
        let needed = self.len.checked_add(additional)?;
        let capacity = needed.saturating_add((needed / 4).max(16));
        self.resize(capacity).or_else(|| self.resize(needed))
    }

    #[inline]
    pub(crate) fn push(&mut self, data: &[u8]) {
        if self.try_reserve(data.len()).is_none() {
            Self::handle_error(self.len.saturating_add(data.len()));
        }
        // SAFETY: there is room for `data`, which cannot overlap memory that
        // `self` borrows mutably.
        unsafe {
            let end = self.data().add(self.len);
            core::ptr::copy_nonoverlapping(data.as_ptr(), end.as_ptr(), data.len());
        }
        self.len += data.len();
    }

    #[inline]
    pub(crate) fn push_byte(&mut self, byte: u8) {
        if self.len == self.capacity && self.try_grow(1).is_none() {
            Self::handle_error(self.len.saturating_add(1));
        }
        // SAFETY: there is room for a byte.
        unsafe { self.data().add(self.len).write(byte) };
        self.len += 1;
    }

    /// Append `data` `n` times, as `_PyBytes_Repeat()` does.
    pub(crate) fn push_repeated(&mut self, data: &[u8], n: usize) {
        let size = data.len().saturating_mul(n);
        if self.try_reserve(size).is_none() {
            Self::handle_error(self.len.saturating_add(size));
        }
        if size == 0 {
            return;
        }
        let start = self.len;
        self.push(data);
        // SAFETY: there is room for `size` bytes from `start`. What is copied is
        // written, and lies before the place that it is copied to.
        unsafe {
            let first = self.data().add(start).as_ptr();
            if let [byte] = *data {
                first.write_bytes(byte, size);
            } else {
                let mut done = data.len();
                while done < size {
                    let copied = done.min(size - done);
                    core::ptr::copy_nonoverlapping(first, first.add(done), copied);
                    done += copied;
                }
            }
        }
        self.len = start + size;
    }

    /// Complete the object. `payload` makes the payload from the place of the
    /// data, which stays there.
    #[inline]
    fn finish_raw(mut self, typ: PyTypeRef, payload: impl FnOnce(NonNull<u8>) -> T) -> *mut Py<T> {
        if (self.capacity != self.len || self.len == 0) && self.resize(self.len).is_none() {
            Self::handle_error(self.len);
        }
        let ptr = self.ptr.cast::<Py<T>>().as_ptr();
        let payload = payload(self.data());
        core::mem::forget(self);
        // SAFETY: the memory is for a `Py<T>`, with the data behind it.
        unsafe { ptr.write(Py::from_parts(payload, typ)) };
        ptr
    }

    /// Complete the object, as [`PyRef::new_ref`] does.
    ///
    /// # Safety
    /// `typ` must be a static type that promises a payload of type `T`, without
    /// a dict, weak references or slots. `payload` must return a payload whose
    /// `trailing_size` is the length of the data.
    #[inline]
    pub(crate) unsafe fn finish(
        self,
        typ: PyTypeRef,
        payload: impl FnOnce(NonNull<u8>) -> T,
    ) -> PyRef<T> {
        debug_assert!(typ.heaptype_ext.is_none());
        let len = self.len;
        let ptr = self.finish_raw(typ, payload);
        // SAFETY: the object is complete, and this is its first reference.
        let object = unsafe { PyRef::<T>::from_non_null(NonNull::new_unchecked(ptr)) };
        debug_assert_eq!(object.trailing_size(), len);
        object
    }
}

impl<T> Drop for ObjectBuilder<T> {
    fn drop(&mut self) {
        if self.capacity == 0 {
            return;
        }
        let size = core::mem::size_of::<Py<T>>() + self.capacity;
        // SAFETY: this is the layout that `ptr` was allocated with.
        unsafe {
            let layout = core::alloc::Layout::from_size_align_unchecked(
                size,
                core::mem::align_of::<Py<T>>(),
            );
            alloc::alloc::dealloc(self.ptr.as_ptr(), layout);
        }
    }
}

impl<T: PyPayload + fmt::Debug> PyRef<T> {
    /// Append `more` to the trailing data in the memory of the object, which the
    /// allocator may be able to extend, as `_PyUnicode_ResizeCompact()` does.
    /// `payload` makes the new payload from the place of the data.
    ///
    /// This is only possible if nothing else can see the object, which is the
    /// part of `_PyUnicode_IsModifiable()` that is true of any object. Otherwise
    /// nothing is done, and the result is `false`.
    ///
    /// # Safety
    /// `payload` must return a payload whose `trailing_size` is the new length
    /// of the data.
    #[inline]
    pub(crate) unsafe fn try_extend_trailing_data(
        &mut self,
        more: &[u8],
        payload: impl FnOnce(NonNull<u8>) -> T,
    ) -> bool {
        let head = &self.as_object().0;
        let len = self.trailing_size();
        if len == 0
            || head.ref_count.get() != 1
            || head.ref_count.is_published()
            || self.as_object().is_gc_tracked()
        {
            return false;
        }
        let new_len = len.saturating_add(more.len());
        let (Some(old), Some(new)) = (
            Py::<T>::trailing_layout(len),
            Py::<T>::trailing_layout(new_len),
        ) else {
            ObjectBuilder::<T>::handle_error(new_len);
        };
        // SAFETY: an object with trailing data has no prefix, so it starts its
        // allocation, whose layout is `old`. As the only reference, `self` can
        // move the object, and there is room for `more` behind the data.
        unsafe {
            let ptr = alloc::alloc::realloc(self.ptr.as_ptr().cast(), old, new.size());
            let Some(ptr) = NonNull::new(ptr) else {
                alloc::alloc::handle_alloc_error(new);
            };
            self.ptr = ptr.cast();
            let data = ptr.add(ObjectBuilder::<T>::HEAD);
            core::ptr::copy_nonoverlapping(more.as_ptr(), data.add(len).as_ptr(), more.len());
            (*ptr.cast::<Py<T>>().as_ptr()).payload = payload(data);
        }
        debug_assert_eq!(self.trailing_size(), new_len);
        true
    }
}

impl<T: PyPayload + core::fmt::Debug> Py<T> {
    /// A new object as it is written into its memory.
    #[inline(always)]
    fn from_parts(payload: T, typ: PyTypeRef) -> Self {
        Self {
            ref_count: RefCount::new(),
            vtable: PyObjVTable::of::<T>(),
            gc_bits: Radium::new(0),
            gc_generation: Radium::new(GC_UNTRACKED),
            gc_owner: Radium::new(GC_NO_OWNER),
            gc_refs: Radium::new(0),
            gc_pointers: Pointers::new(),
            typ: PyAtomicRef::from(typ),
            payload,
        }
    }

    /// Allocate a new Py, optionally with prefix(es).
    /// Returns a raw pointer to the Py (NOT the allocation start).
    /// Layout: `[WeakRefList?][PyAtomicRef<Option<PyObject>>; N][ObjExt?][Py<T>]`
    fn new(payload: T, typ: PyTypeRef, dict: Option<PyDictRef>) -> *mut Self {
        let member_count = typ.slots.member_count;
        let needs_ext = typ
            .slots
            .flags
            .has_feature(crate::types::PyTypeFlags::HAS_DICT)
            || member_count > 0;
        let needs_weakref = typ
            .slots
            .flags
            .has_feature(crate::types::PyTypeFlags::HAS_WEAKREF);
        debug_assert!(
            needs_ext || dict.is_none(),
            "dict passed to type '{}' without HAS_DICT flag",
            typ.name()
        );

        if needs_ext || needs_weakref {
            // Build layout left-to-right: [WeakRefList?][slots?][ObjExt?][Py]
            let mut layout = core::alloc::Layout::from_size_align(0, 1).unwrap();

            let weakref_start = if needs_weakref {
                let (combined, offset) = layout
                    .extend(core::alloc::Layout::new::<WeakRefList>())
                    .unwrap();
                layout = combined;
                Some(offset)
            } else {
                None
            };

            let slots_start = if let Some(region) = slot_region_layout(member_count) {
                let (combined, offset) = layout.extend(region).unwrap();
                layout = combined;
                Some(offset)
            } else {
                None
            };

            let ext_start = if needs_ext {
                let (combined, offset) =
                    layout.extend(core::alloc::Layout::new::<ObjExt>()).unwrap();
                layout = combined;
                Some(offset)
            } else {
                None
            };

            let (combined, inner_offset) =
                layout.extend(core::alloc::Layout::new::<Self>()).unwrap();
            let combined = combined.pad_to_align();

            let alloc_ptr = unsafe { alloc::alloc::alloc(combined) };
            if alloc_ptr.is_null() {
                alloc::alloc::handle_alloc_error(combined);
            }
            // Expose provenance so ext_ref()/weakref_list_ref() can reconstruct
            alloc_ptr.expose_provenance();

            unsafe {
                if let Some(offset) = slots_start {
                    let region = slot_region_layout(member_count).unwrap();
                    let cell = core::mem::size_of::<PyAtomicRef<Option<PyObject>>>();
                    let first = alloc_ptr.add(offset + region.size() - member_count * cell);
                    let cells = first.cast::<PyAtomicRef<Option<PyObject>>>();
                    for i in 0..member_count {
                        cells
                            .add(i)
                            .write(PyAtomicRef::<Option<PyObject>>::new_empty());
                    }
                }

                if let Some(offset) = ext_start {
                    let ext_ptr = alloc_ptr.add(offset) as *mut ObjExt;
                    let has_dict = typ
                        .slots
                        .flags
                        .has_feature(crate::types::PyTypeFlags::HAS_DICT);
                    let inline_values = typ
                        .slots
                        .flags
                        .has_feature(crate::types::PyTypeFlags::INLINE_VALUES);
                    ext_ptr.write(ObjExt::new(dict, has_dict, inline_values));
                }

                if let Some(offset) = weakref_start {
                    let weakref_ptr = alloc_ptr.add(offset) as *mut WeakRefList;
                    weakref_ptr.write(WeakRefList::new());
                }

                let inner_ptr = alloc_ptr.add(inner_offset) as *mut Self;
                inner_ptr.write(Self::from_parts(payload, typ));
                inner_ptr
            }
        } else if T::HAS_TRAILING_DATA && typ.heaptype_ext.is_none() {
            let data = payload.trailing_data();
            let mut object = ObjectBuilder::with_capacity(data.len());
            object.push(data);
            object.finish_raw(typ, |data| {
                let mut payload = payload;
                // SAFETY: `data` is the copy that was just pushed.
                unsafe { payload.set_trailing_data(data) };
                payload
            })
        } else {
            Box::into_raw(Box::new(Self::from_parts(payload, typ)))
        }
    }
}

/// Thread-local freelist storage for reusing object allocations.
///
/// Wraps a `Vec<*mut PyObject>`. On thread teardown, `Drop` frees raw
/// `Py<T>` allocations without running payload destructors to avoid
/// accessing already-destroyed thread-local storage (GC state, other freelists).
pub(crate) struct FreeList<T: PyPayload> {
    items: Vec<*mut PyObject>,
    _marker: core::marker::PhantomData<T>,
}

impl<T: PyPayload> FreeList<T> {
    pub(crate) const fn new() -> Self {
        Self {
            items: Vec::new(),
            _marker: core::marker::PhantomData,
        }
    }
}

impl<T: PyPayload> Default for FreeList<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: PyPayload> Drop for FreeList<T> {
    fn drop(&mut self) {
        // During thread teardown, we cannot safely run destructors on cached
        // objects because their Drop impls may access thread-local storage
        // (GC state, other freelists) that is already destroyed.
        // Instead, free just the raw allocation. The payload's heap fields
        // (BigInt, PyObjectRef, etc.) are leaked, but this is bounded by
        // MAX_FREELIST per type per thread.
        for ptr in self.items.drain(..) {
            unsafe {
                alloc::alloc::dealloc(ptr as *mut u8, core::alloc::Layout::new::<Py<T>>());
            }
        }
    }
}

impl<T: PyPayload> FreeList<T> {
    #[inline]
    pub(crate) unsafe fn push_local(
        key: &'static std::thread::LocalKey<core::cell::RefCell<Self>>,
        obj: *mut PyObject,
    ) -> bool {
        key.try_with(|cell| {
            if let Ok(mut list) = cell.try_borrow_mut()
                && list.items.len() < T::MAX_FREELIST
            {
                list.items.push(obj);
                true
            } else {
                false
            }
        })
        .unwrap_or(false)
    }

    #[inline]
    pub(crate) fn pop_local(
        key: &'static std::thread::LocalKey<core::cell::RefCell<Self>>,
    ) -> Option<NonNull<PyObject>> {
        key.try_with(|cell| NonNull::new(cell.try_borrow_mut().ok()?.items.pop()?))
            .ok()
            .flatten()
    }
}

impl<T: PyPayload> core::ops::Deref for FreeList<T> {
    type Target = Vec<*mut PyObject>;
    fn deref(&self) -> &Self::Target {
        &self.items
    }
}

impl<T: PyPayload> core::ops::DerefMut for FreeList<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.items
    }
}

/// The `PyObjectRef` is one of the most used types. It is a reference to a
/// python object. A single python object can have multiple references, and
/// this reference counting is accounted for by this type. Use the `.clone()`
/// method to create a new reference and increment the amount of references
/// to the python object by 1.
pub type PyObjectRef = PyRef<PyObject>;

#[repr(transparent)]
pub struct PyObject(Py<Erased>);

impl ToOwned for PyObject {
    type Owned = PyObjectRef;

    #[inline(always)]
    fn to_owned(&self) -> Self::Owned {
        self.0.ref_count.inc();
        PyObjectRef {
            ptr: NonNull::from(self).cast(),
            marker: PhantomData,
        }
    }
}

impl PyObject {
    /// Atomically try to create a strong reference.
    /// Returns `None` if the strong count is already 0 (object being destroyed).
    /// Uses CAS to prevent the TOCTOU race between checking strong_count and
    /// incrementing it.
    #[inline]
    pub fn try_to_owned(&self) -> Option<PyObjectRef> {
        if self.0.ref_count.safe_inc() {
            Some(PyObjectRef {
                ptr: NonNull::from(self).cast(),
                marker: PhantomData,
            })
        } else {
            None
        }
    }

    /// Like [`try_to_owned`](Self::try_to_owned), but from a raw pointer.
    ///
    /// Uses `addr_of!` to access `ref_count` without forming `&PyObject`,
    /// minimizing the borrow scope when the pointer may be stale
    /// (e.g. cache-hit paths protected by version guards).
    ///
    /// # Safety
    /// `ptr` must point to a live (not yet deallocated) `PyObject`, or to
    /// memory whose `ref_count` field is still atomically readable
    /// (same guarantee as `_Py_TryIncRefShared`).
    #[inline]
    pub unsafe fn try_to_owned_from_ptr(ptr: *mut Self) -> Option<PyObjectRef> {
        let inner = ptr.cast::<Py<Erased>>();
        let ref_count = unsafe { &*core::ptr::addr_of!((*inner).ref_count) };
        if ref_count.safe_inc() {
            Some(PyObjectRef {
                ptr: unsafe { NonNull::new_unchecked(ptr) },
                marker: PhantomData,
            })
        } else {
            None
        }
    }

    /// Mark this object as published to a lock-free cache. Its memory
    /// reclamation is deferred through QSBR (see `object::qsbr`) so that
    /// concurrent try-incref readers never touch freed memory.
    pub(crate) fn mark_cache_published(&self) {
        self.0.ref_count.mark_published();
    }
}

impl PyObjectRef {
    #[inline(always)]
    #[must_use]
    pub const fn into_raw(self) -> NonNull<PyObject> {
        let ptr = self.ptr;
        core::mem::forget(self);
        ptr
    }

    /// # Safety
    /// The raw pointer must have been previously returned from a call to
    /// [`PyObjectRef::into_raw`]. The user is responsible for ensuring that the inner data is not
    /// dropped more than once due to mishandling the reference count by calling this function
    /// too many times.
    #[inline(always)]
    #[must_use]
    pub const unsafe fn from_raw(ptr: NonNull<PyObject>) -> Self {
        Self {
            ptr: ptr.cast(),
            marker: PhantomData,
        }
    }

    /// Attempt to downcast this reference to a subclass.
    ///
    /// If the downcast fails, the original ref is returned in as `Err` so
    /// another downcast can be attempted without unnecessary cloning.
    #[inline(always)]
    pub fn downcast<T: PyPayload>(self) -> Result<PyRef<T>, Self> {
        if self.downcastable::<T>() {
            Ok(unsafe { self.downcast_unchecked() })
        } else {
            Err(self)
        }
    }

    pub fn try_downcast<T: PyPayload>(self, vm: &VirtualMachine) -> PyResult<PyRef<T>> {
        T::try_downcast_from(&self, vm)?;
        Ok(unsafe { self.downcast_unchecked() })
    }

    /// Force to downcast this reference to a subclass.
    ///
    /// # Safety
    /// T must be the exact payload type
    #[inline(always)]
    #[must_use]
    pub unsafe fn downcast_unchecked<T>(self) -> PyRef<T> {
        // PyRef::from_obj_unchecked(self)
        // manual impl to avoid assertion
        let obj = ManuallyDrop::new(self);
        PyRef {
            ptr: obj.ptr,
            marker: PhantomData,
        }
    }

    // ideally we'd be able to define these in pyobject.rs, but method visibility rules are weird

    /// Attempt to downcast this reference to the specific class that is associated `T`.
    ///
    /// If the downcast fails, the original ref is returned in as `Err` so
    /// another downcast can be attempted without unnecessary cloning.
    #[inline]
    pub fn downcast_exact<T: PyPayload>(self, vm: &VirtualMachine) -> Result<PyRefExact<T>, Self> {
        if self.class().is(T::class(&vm.ctx)) && self.downcastable::<T>() {
            // SAFETY: just checked that downcastable::<T>()
            Ok(unsafe { PyRefExact::new_unchecked(PyRef::from_obj_unchecked(self)) })
        } else {
            Err(self)
        }
    }
}

/// This interpreter's `managed_static_type_state.tp_weaklist`.
/// No current VM and a static type: no list (never the object header).
fn static_type_weaklist(index: u32, vm: Option<&VirtualMachine>) -> Option<&WeakRefList> {
    if let Some(vm) = vm {
        return Some(&vm.state.types.slot(index).weaklist);
    }
    let ptr = crate::vm::thread::try_with_current_vm(|vm| {
        core::ptr::from_ref(&vm.state.types.slot(index).weaklist)
    })?;
    // SAFETY: buckets are never moved or freed until `StaticTypesState` drops.
    // A successful current-VM lookup means this thread is attached to that
    // interpreter for the rest of the caller.
    Some(unsafe { &*ptr })
}

impl PyObject {
    /// `_PyObject_GET_WEAKREFS_LISTPTR`: static types use this interpreter's
    /// `slot.weaklist`; everything else uses the object header.
    #[inline]
    fn weak_ref_list(&self) -> Option<&WeakRefList> {
        self.weak_ref_list_for(None)
    }

    /// Same as `weak_ref_list`, using `vm.state.types` instead of TLS.
    #[inline]
    fn weak_ref_list_vm<'a>(&'a self, vm: &'a VirtualMachine) -> Option<&'a WeakRefList> {
        self.weak_ref_list_for(Some(vm))
    }

    #[inline]
    fn weak_ref_list_for<'a>(&'a self, vm: Option<&'a VirtualMachine>) -> Option<&'a WeakRefList> {
        if let Some(typ) = PyType::check(self) {
            let index = typ.static_type_index.load(Ordering::Relaxed);
            if index != 0 {
                return static_type_weaklist(index, vm);
            }
        }
        self.0.weakref_list_ref()
    }

    /// Returns the first weakref in the weakref list, if any.
    pub(crate) fn get_weakrefs(&self) -> Option<PyObjectRef> {
        let wrl = self.weak_ref_list()?;
        let _lock = weakref_lock::lock(self as *const Self as usize);
        let head_ptr = wrl.head.load(Ordering::Relaxed);
        if head_ptr.is_null() {
            None
        } else {
            let head = unsafe { &*head_ptr };
            if head.ref_count.safe_inc() {
                Some(unsafe { PyRef::<PyWeak>::from_raw(head_ptr) }.into())
            } else {
                None
            }
        }
    }

    pub(crate) fn downgrade_with_weakref_typ_opt(
        &self,
        callback: Option<PyObjectRef>,
        // a reference to weakref_type **specifically**
        typ: PyTypeRef,
    ) -> Option<PyRef<PyWeak>> {
        self.weak_ref_list()
            .map(|wrl| wrl.add(self, typ, true, false, callback, None))
    }

    pub(crate) fn downgrade_with_typ(
        &self,
        callback: Option<PyObjectRef>,
        typ: PyTypeRef,
        vm: &VirtualMachine,
    ) -> PyResult<PyRef<PyWeak>> {
        // Check HAS_WEAKREF flag first
        if !self
            .class()
            .slots
            .flags
            .has_feature(crate::types::PyTypeFlags::HAS_WEAKREF)
        {
            return Err(vm.new_type_error(format!(
                "cannot create weak reference to '{}' object",
                self.class().name()
            )));
        }
        let dict = if typ
            .slots
            .flags
            .has_feature(crate::types::PyTypeFlags::HAS_DICT)
        {
            Some(vm.ctx.new_dict())
        } else {
            None
        };
        let cls_is_weakref = typ.is(vm.ctx.types.weakref_type);
        let cls_is_weakproxy =
            typ.is(vm.ctx.types.weakproxy_type) || typ.is(vm.ctx.types.weakcallableproxy_type);
        let wrl = self.weak_ref_list_vm(vm).ok_or_else(|| {
            vm.new_type_error(format!(
                "cannot create weak reference to '{}' object",
                self.class().name()
            ))
        })?;
        Ok(wrl.add(self, typ, cls_is_weakref, cls_is_weakproxy, callback, dict))
    }

    pub fn downgrade(
        &self,
        callback: Option<PyObjectRef>,
        vm: &VirtualMachine,
    ) -> PyResult<PyRef<PyWeak>> {
        self.downgrade_with_typ(callback, vm.ctx.types.weakref_type.to_owned(), vm)
    }

    pub fn clear_weak_refs(&self) {
        if let Some(wrl) = self.weak_ref_list() {
            wrl.clear(self);
        }
    }

    pub fn get_weak_references(&self) -> Option<Vec<PyRef<PyWeak>>> {
        self.weak_ref_list()
            .map(|wrl| wrl.get_weak_references(self))
    }

    #[deprecated(note = "use downcastable instead")]
    #[inline(always)]
    pub fn payload_is<T: PyPayload>(&self) -> bool {
        self.downcastable::<T>()
    }

    /// Force to return payload as T.
    ///
    /// # Safety
    /// The actual payload type must be T.
    #[deprecated(note = "use downcast_unchecked_ref instead")]
    #[inline(always)]
    pub const unsafe fn payload_unchecked<T: PyPayload>(&self) -> &T {
        // we cast to a Py<T> first because we don't know T's exact offset because of
        // varying alignment, but once we get a Py<T> the compiler can get it for us
        let inner = unsafe { &*(&self.0 as *const Py<Erased> as *const Py<T>) };
        &inner.payload
    }

    #[deprecated(note = "use downcast_ref instead")]
    #[inline(always)]
    pub fn payload<T: PyPayload>(&self) -> Option<&T> {
        #[allow(deprecated)]
        if self.payload_is::<T>() {
            #[allow(deprecated)]
            Some(unsafe { self.payload_unchecked() })
        } else {
            None
        }
    }

    #[inline(always)]
    pub fn class(&self) -> &Py<PyType> {
        &self.0.typ
    }

    /// # Safety
    /// The payload of this object must be the one that `typ` promises. See
    /// [`PyRef::new_ref`].
    pub(crate) unsafe fn set_class(&self, typ: PyTypeRef, vm: &VirtualMachine) {
        self.0.typ.swap_to_temporary_refs(typ, vm);
    }

    #[deprecated(note = "use downcast_ref_if_exact instead")]
    #[inline(always)]
    pub fn payload_if_exact<T: PyPayload>(&self, vm: &VirtualMachine) -> Option<&T> {
        if self.class().is(T::class(&vm.ctx)) {
            #[allow(deprecated)]
            self.payload()
        } else {
            None
        }
    }

    #[inline(always)]
    pub(crate) fn instance_dict(&self) -> Option<&InstanceDict> {
        let ext = self.0.ext_ref()?;
        let (flags, _) = self.0.read_type_flags();
        if flags.contains(&crate::types::PyTypeFlags::HAS_DICT) {
            Some(&ext.dict)
        } else {
            None
        }
    }

    /// `_PyObject_InlineValues(obj)->valid` when the type has INLINE_VALUES.
    #[inline]
    pub fn has_inline_values(&self) -> bool {
        self.class()
            .slots
            .flags
            .has_feature(crate::types::PyTypeFlags::INLINE_VALUES)
            && self
                .instance_dict()
                .is_some_and(InstanceDict::inline_values_valid)
    }

    #[inline(always)]
    pub fn dict(&self) -> Option<PyDictRef> {
        self.instance_dict().and_then(|d| d.get())
    }

    /// Whether this object currently has an instance dict, without cloning it.
    ///
    /// `false` both for an object with no dict slot and for one whose slot is
    /// still empty, which is what `dict().is_none()` reports.
    #[inline(always)]
    pub fn has_instance_dict(&self) -> bool {
        self.instance_dict()
            .is_some_and(|d| d.with(|dict| dict.is_some()))
    }

    /// Run `f` on the instance dict without cloning it; see [`InstanceDict::with`].
    #[inline(always)]
    pub(crate) fn with_instance_dict<R>(
        &self,
        f: impl FnOnce(Option<&Py<crate::builtins::PyDict>>) -> R,
    ) -> R {
        match self.instance_dict() {
            Some(d) => d.with(f),
            None => f(None),
        }
    }

    /// Set the dict field. Returns `Err(dict)` if this object does not have a dict field
    /// in the first place.
    pub fn set_dict(&self, dict: Option<PyDictRef>) -> Result<(), Option<PyDictRef>> {
        match self.instance_dict() {
            Some(d) => {
                d.set(dict);
                Ok(())
            }
            None => Err(dict),
        }
    }

    #[deprecated(note = "use downcast_ref instead")]
    #[inline(always)]
    pub fn payload_if_subclass<T: crate::PyPayload>(&self, vm: &VirtualMachine) -> Option<&T> {
        if self.class().fast_issubclass(T::class(&vm.ctx)) {
            #[allow(deprecated)]
            self.payload()
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn typeid(&self) -> TypeId {
        self.0.vtable.typeid
    }

    /// Check if this object can be downcast to T.
    #[inline(always)]
    pub fn downcastable<T: PyPayload>(&self) -> bool {
        self.typeid() == T::PAYLOAD_TYPE_ID && unsafe { T::validate_downcastable_from(self) }
    }

    /// Attempt to downcast this reference to a subclass.
    pub fn try_downcast_ref<'a, T: PyPayload>(
        &'a self,
        vm: &VirtualMachine,
    ) -> PyResult<&'a Py<T>> {
        T::try_downcast_from(self, vm)?;
        Ok(unsafe { self.downcast_unchecked_ref::<T>() })
    }

    /// Attempt to downcast this reference to a subclass.
    #[inline(always)]
    pub fn downcast_ref<T: PyPayload>(&self) -> Option<&Py<T>> {
        if self.downcastable::<T>() {
            // SAFETY: just checked that the payload is T, and PyRef is repr(transparent) over
            // PyObjectRef
            Some(unsafe { self.downcast_unchecked_ref::<T>() })
        } else {
            None
        }
    }

    #[inline(always)]
    pub fn downcast_ref_if_exact<T: PyPayload>(&self, vm: &VirtualMachine) -> Option<&Py<T>> {
        // PyRef::new_ref requires the payload that the class promises, so the
        // class decides, unless T narrows a class that it shares with another
        // payload.
        let is_exact = self.class().is(T::class(&vm.ctx))
            // SAFETY: the class promises a payload rooted at T::PAYLOAD_TYPE_ID.
            && (!T::NARROWS_CLASS || unsafe { T::validate_downcastable_from(self) });
        // SAFETY: just checked that the payload is a valid T.
        is_exact.then(|| unsafe { self.downcast_unchecked_ref::<T>() })
    }

    /// # Safety
    /// T must be the exact payload type
    #[inline(always)]
    pub unsafe fn downcast_unchecked_ref<T: PyPayload>(&self) -> &Py<T> {
        debug_assert!(self.downcastable::<T>());
        // SAFETY: requirements forwarded from caller
        unsafe { &*(self as *const Self as *const Py<T>) }
    }

    #[inline(always)]
    pub fn strong_count(&self) -> usize {
        self.0.ref_count.get()
    }

    #[inline]
    pub fn weak_count(&self) -> Option<usize> {
        self.weak_ref_list().map(|wrl| wrl.count(self))
    }

    #[inline(always)]
    pub const fn as_raw(&self) -> *const Self {
        self
    }

    /// Check if the object has been finalized (__del__ already called).
    /// _PyGC_FINALIZED in Py_GIL_DISABLED mode.
    #[inline]
    pub fn gc_finalized(&self) -> bool {
        GcBits::from_bits_retain(self.0.gc_bits.load(Ordering::Relaxed)).contains(GcBits::FINALIZED)
    }

    /// Mark the object as finalized. Should be called before __del__.
    /// _PyGC_SET_FINALIZED in Py_GIL_DISABLED mode.
    #[inline]
    pub(crate) fn set_gc_finalized(&self) {
        self.set_gc_bit(GcBits::FINALIZED);
    }

    /// Set a GC bit atomically.
    #[inline]
    pub(crate) fn set_gc_bit(&self, bit: GcBits) {
        self.0.gc_bits.fetch_or(bit.bits(), Ordering::Relaxed);
    }

    /// Get the GC generation index for this object.
    #[inline]
    pub(crate) fn gc_generation(&self) -> u8 {
        self.0.gc_generation.load(Ordering::Relaxed)
    }

    /// Set the GC generation index for this object.
    /// Must only be called while holding the generation list's write lock.
    #[inline]
    pub(crate) fn set_gc_generation(&self, generation: u8) {
        self.0.gc_generation.store(generation, Ordering::Relaxed);
    }

    /// [`Self::gc_generation`], ordered after everything that preceded
    /// [`Self::set_gc_untracked_release`].
    #[inline]
    pub(crate) fn gc_generation_acquire(&self) -> u8 {
        self.0.gc_generation.load(Ordering::Acquire)
    }

    /// Mark an object as being on no list, as the last access to it by a thread
    /// that holds no reference. Must be called under the list's write lock.
    #[inline]
    pub(crate) fn set_gc_untracked_release(&self) {
        self.0.gc_generation.store(GC_UNTRACKED, Ordering::Release);
    }

    /// The tag of the interpreter that tracks this object. Stale once the object
    /// is untracked.
    #[inline]
    pub(crate) fn gc_owner(&self) -> GcOwner {
        self.0.gc_owner.load(Ordering::Relaxed)
    }

    /// Set the owning interpreter. Written by `track_object` before the object
    /// enters a generation list.
    #[inline]
    pub(crate) fn set_gc_owner(&self, owner: GcOwner) {
        self.0.gc_owner.store(owner, Ordering::Relaxed);
    }

    /// Enter the running collection's candidate set, with `strong_count` as the
    /// count to subtract internal references from. A count too large to hold is
    /// taken as reachable outright, rather than clipped to a number the
    /// subtraction could still walk down to zero.
    #[inline]
    pub(crate) fn start_gc_refs(&self, strong_count: usize) {
        let refs = if strong_count >= GC_REACHABLE as usize {
            GC_REACHABLE
        } else {
            strong_count as u32
        };
        self.0.gc_refs.store(refs, Ordering::Relaxed);
        self.set_gc_bit(GcBits::COLLECTING);
    }

    /// The count the running collection is working with.
    #[inline]
    pub(crate) fn gc_refs(&self) -> u32 {
        self.0.gc_refs.load(Ordering::Relaxed)
    }

    /// Whether this object is in the running collection's candidate set.
    #[inline]
    pub(crate) fn is_gc_collecting(&self) -> bool {
        GcBits::from_bits_retain(self.0.gc_bits.load(Ordering::Relaxed))
            .contains(GcBits::COLLECTING)
    }

    /// Take off one reference held from inside the candidate set. A count that
    /// did not fit stands for more references than every subtraction together
    /// could take off, so it stays where [`Self::start_gc_refs`] put it.
    #[inline]
    pub(crate) fn subtract_gc_ref(&self) {
        let refs = self.0.gc_refs.load(Ordering::Relaxed);
        if refs == GC_REACHABLE {
            return;
        }
        self.0
            .gc_refs
            .store(refs.saturating_sub(1), Ordering::Relaxed);
    }

    /// Mark the object reachable, answering whether this call was the one that
    /// did it.
    #[inline]
    pub(crate) fn mark_gc_reachable(&self) -> bool {
        if self.0.gc_refs.load(Ordering::Relaxed) == GC_REACHABLE {
            return false;
        }
        self.0.gc_refs.store(GC_REACHABLE, Ordering::Relaxed);
        true
    }

    /// Leave the candidate set, whatever the collection concluded.
    #[inline]
    pub(crate) fn end_gc_refs(&self) {
        self.0
            .gc_bits
            .fetch_and(!GcBits::COLLECTING.bits(), Ordering::Relaxed);
    }

    /// _PyObject_GC_TRACK
    #[inline]
    pub(crate) fn set_gc_tracked(&self) {
        self.set_gc_bit(GcBits::TRACKED);
    }

    /// Like [`Self::set_gc_tracked`], but for an object whose `gc_bits` is
    /// still known to be `0` (right after allocation or a freelist pop, both
    /// of which zero it). Writes the tracked bit with a plain relaxed store
    /// instead of `set_gc_tracked`'s `fetch_or`: on the per-allocation hot
    /// path, a read-modify-write is measurably pricier than a store even
    /// with no contention.
    ///
    /// # Safety (debug-checked)
    /// Caller must ensure `gc_bits` is currently `0`.
    #[inline]
    pub(crate) fn init_gc_tracked_bit(&self) {
        debug_assert_eq!(
            self.0.gc_bits.load(Ordering::Relaxed),
            0,
            "init_gc_tracked_bit called on an object with non-zero gc_bits"
        );
        self.0
            .gc_bits
            .store(GcBits::TRACKED.bits(), Ordering::Relaxed);
    }

    /// _PyObject_GC_UNTRACK
    #[inline]
    pub(crate) fn clear_gc_tracked(&self) {
        self.0
            .gc_bits
            .fetch_and(!GcBits::TRACKED.bits(), Ordering::Relaxed);
    }

    #[inline(always)] // the outer function is never inlined
    fn drop_slow_inner(&self) -> Result<(), ()> {
        // __del__ is mostly not implemented
        #[inline(never)]
        #[cold]
        fn call_slot_del(
            zelf: &PyObject,
            slot_del: fn(&PyObject, &VirtualMachine) -> PyResult<()>,
        ) -> Result<(), ()> {
            let ret = crate::vm::thread::with_vm(zelf, |vm| {
                // Temporarily resurrect (0→2) so ref_count stays positive
                // during __del__, preventing safe_inc from seeing 0.
                zelf.0.ref_count.inc_by(2);

                {
                    let _raised = vm.preserve_raised_exception();
                    let del_method = zelf.get_class_attr(identifier!(vm, __del__)).unwrap();
                    if let Err(e) = slot_del(zelf, vm) {
                        let msg = del_method
                            .repr(vm)
                            .ok()
                            .map(|r| format!("Exception ignored while calling deallocator {r}"));
                        vm.run_unraisable(e, msg, vm.ctx.none());
                    }
                }

                // Undo the temporary resurrection. Always remove both
                // temporary refs; the second dec returns true only when
                // ref_count drops to 0 (no resurrection).
                let _ = zelf.0.ref_count.dec();
                zelf.0.ref_count.dec()
            });
            match ret {
                // the decref set ref_count back to 0
                Some(true) => Ok(()),
                // we've been resurrected by __del__
                Some(false) => Err(()),
                None => Ok(()),
            }
        }

        // __del__ should only be called once (like _PyGC_FINALIZED check in GIL_DISABLED)
        // We call __del__ BEFORE clearing weakrefs to allow the finalizer to access
        // the object's weak references if needed.
        let del = self.class().slots().del.load();
        if let Some(slot_del) = del
            && !self.gc_finalized()
        {
            // Skip the (comparatively expensive) VM attach in `call_slot_del`
            // when the type says its `del` is a documented no-op for this
            // object right now — e.g. a generator/coroutine that already
            // ran to completion. See `PyTypeSlots::del_needed`.
            let needs_del = self
                .class()
                .slots
                .del_needed
                .load()
                .is_none_or(|check| check(self));
            if needs_del {
                self.set_gc_finalized();
                call_slot_del(self, slot_del)?;
            }
        }

        // Clear weak refs AFTER __del__.
        // GC clears callback-bearing weakrefs before finalizers and the rest later,
        // but for direct deallocation (drop_slow_inner), we need to allow the finalizer
        // to run without triggering use-after-free from WeakRefList operations.
        // `_PyObject_GET_WEAKREFS_LISTPTR_FROM_OFFSET`: static types are immortal.
        debug_assert!(
            PyType::check(self)
                .is_none_or(|typ| typ.static_type_index.load(Ordering::Relaxed) == 0)
        );
        if let Some(wrl) = self.0.weakref_list_ref() {
            wrl.clear(self);
        }

        Ok(())
    }

    /// _Py_Dealloc: dispatch to type's dealloc
    #[inline(never)]
    unsafe fn drop_slow(ptr: NonNull<Self>) {
        let dealloc = unsafe { ptr.as_ref().0.vtable.dealloc };
        unsafe { dealloc(ptr.as_ptr()) }
    }

    /// # Safety
    /// This call will make the object live forever: it marks the object both
    /// interned and immortal (see [`Self::make_immortal`]), so no `__del__`
    /// and no weakref callback will ever run for it.
    pub(crate) unsafe fn mark_intern(&self) {
        self.0.ref_count.leak();
    }

    pub(crate) fn is_interned(&self) -> bool {
        self.0.ref_count.is_leaked()
    }

    /// Make this object live for the whole process (PEP 683).
    ///
    /// Every later reference operation on it becomes a relaxed load and a
    /// branch instead of an atomic read-modify-write — and a decref in
    /// particular stops paying for a `Release` store, which is the expensive
    /// half of the pair on a weakly ordered target. `RefCount`'s `IMMORTAL`
    /// documents the full invariant; the parts that bind a caller:
    ///
    /// * The object is never deallocated, so its `__del__` and its weakref
    ///   callbacks never run. Only grant this to something an owner already
    ///   keeps for the whole process — a `static_cell`, the [`Context`], the
    ///   string pool.
    /// * [`Self::strong_count`] reports a number far past any real total, so
    ///   the object stays out of every `strong_count() == 1` in-place-mutation
    ///   fast path and the cycle collector reads it as a permanent root.
    ///
    /// This is *not* interning: [`Self::is_interned`] answers from a separate
    /// bit and keeps meaning "this string is the pool's copy".
    ///
    /// [`Context`]: crate::vm::Context
    #[inline]
    pub fn make_immortal(&self) {
        self.0.ref_count.make_immortal();
    }

    /// Whether this object lives for the whole process.
    #[inline(always)]
    #[must_use]
    pub fn is_immortal(&self) -> bool {
        self.0.ref_count.is_immortal()
    }

    pub(crate) fn get_slot(&self, byte_offset: isize) -> Option<PyObjectRef> {
        self.slot_cell_at(byte_offset).load_owned()
    }

    pub(crate) fn set_slot(&self, byte_offset: isize, value: Option<PyObjectRef>) {
        drop(self.slot_cell_at(byte_offset).store(value));
    }

    pub(crate) fn take_slot(&self, byte_offset: isize) -> Option<PyObjectRef> {
        self.slot_cell_at(byte_offset).store(None)
    }

    fn slot_cell_at(&self, byte_offset: isize) -> &PyAtomicRef<Option<Self>> {
        let addr = (self as *const Self as *const u8)
            .addr()
            .wrapping_add(byte_offset as usize);
        let ptr = core::ptr::with_exposed_provenance::<PyAtomicRef<Option<Self>>>(addr);
        // SAFETY: `byte_offset` addresses an object-pointer cell. Nullable and
        // non-null cells share this layout; member loads go through the nullable view.
        unsafe { &*ptr }
    }

    /// `PyObject_GC_UnTrack`: take this object off the GC lists. No-op if it is
    /// not tracked.
    pub fn gc_untrack(&self) {
        if self.is_gc_tracked() {
            // SAFETY: `self` is alive, so its GC links are valid.
            unsafe { crate::gc_state::untrack_object(NonNull::from(self)) };
        }
    }

    /// _PyObject_GC_IS_TRACKED
    pub fn is_gc_tracked(&self) -> bool {
        GcBits::from_bits_retain(self.0.gc_bits.load(Ordering::Relaxed)).contains(GcBits::TRACKED)
    }

    /// Whether this object's payload or instance storage can own GC edges.
    /// Unlike is_gc_tracked, this also covers temporarily untracked objects.
    #[inline]
    pub(crate) fn gc_may_have_edges(&self) -> bool {
        self.0.vtable.trace.is_some()
            || self.class().heaptype_ext.is_some()
            || self.0.ext_ref().is_some()
    }

    /// Get the referents (objects directly referenced) of this object.
    /// Uses the full traverse including dict and slots.
    pub fn gc_get_referents(&self) -> Vec<PyObjectRef> {
        let mut result = Vec::new();
        self.0.traverse(&mut |child: &Self| {
            result.push(child.to_owned());
        });
        result
    }

    /// Call __del__ if present, without triggering object deallocation.
    /// Used by GC to call finalizers before breaking cycles.
    /// This allows proper resurrection detection.
    /// PyObject_CallFinalizerFromDealloc
    pub fn try_call_finalizer(&self) {
        let del = self.class().slots().del.load();
        if let Some(slot_del) = del
            && !self.gc_finalized()
            && self
                .class()
                .slots
                .del_needed
                .load()
                .is_none_or(|check| check(self))
        {
            // Mark as finalized BEFORE calling __del__ to prevent double-call
            // This ensures drop_slow_inner() won't call __del__ again
            self.set_gc_finalized();
            let result = crate::vm::thread::with_vm(self, |vm| {
                let _raised = vm.preserve_raised_exception();
                if let Err(e) = slot_del(self, vm)
                    && let Some(del_method) = self.get_class_attr(identifier!(vm, __del__))
                {
                    let msg = del_method
                        .repr(vm)
                        .ok()
                        .map(|r| format!("Exception ignored while calling deallocator {r}"));
                    vm.run_unraisable(e, msg, vm.ctx.none());
                }
            });
            let _ = result;
        }
    }

    /// Clear callback-bearing weakrefs before finalizers and return callbacks
    /// belonging to reachable weakrefs for invocation outside the list lock.
    pub fn gc_clear_weakrefs_collect_callbacks(
        &self,
        is_unreachable: &impl Fn(&Self) -> bool,
    ) -> Vec<(PyRef<PyWeak>, PyObjectRef)> {
        // `_PyObject_GET_WEAKREFS_LISTPTR_FROM_OFFSET`: static types are untracked.
        debug_assert!(
            PyType::check(self)
                .is_none_or(|typ| typ.static_type_index.load(Ordering::Relaxed) == 0)
        );
        if let Some(wrl) = self.0.weakref_list_ref() {
            wrl.clear_for_gc_collect_callbacks(self, is_unreachable)
        } else {
            vec![]
        }
    }

    /// Clear weakrefs both in and pointing into the final unreachable set.
    /// Callback edges remain owned until tp_clear or deallocation.
    pub(crate) fn gc_clear_weakrefs(&self) {
        if let Some(weakref) = self.downcast_ref::<PyWeak>() {
            weakref.clear_ref();
        }
        // `_PyObject_GET_WEAKREFS_LISTPTR_FROM_OFFSET`: static types are untracked.
        debug_assert!(
            PyType::check(self)
                .is_none_or(|typ| typ.static_type_index.load(Ordering::Relaxed) == 0)
        );
        if let Some(wrl) = self.0.weakref_list_ref() {
            wrl.clear_refs_no_callbacks(self);
        }
    }

    /// Get raw pointers to referents without incrementing reference counts.
    /// This is used during GC to avoid reference count manipulation.
    /// tp_traverse visits objects without incref
    ///
    /// # Safety
    /// The returned pointers are only valid as long as the object is alive
    /// and its contents haven't been modified.
    pub unsafe fn gc_get_referent_ptrs(&self) -> Vec<NonNull<Self>> {
        let mut result = Vec::new();
        unsafe { self.gc_extend_referent_ptrs(&mut result) };
        result
    }

    /// Append this object's referents to `out`, for a caller that holds many
    /// objects' referents in one buffer rather than one buffer each.
    ///
    /// # Safety
    /// Same as [`Self::gc_get_referent_ptrs`].
    pub unsafe fn gc_extend_referent_ptrs(&self, out: &mut Vec<NonNull<Self>>) {
        // Traverse the entire object including dict and slots
        self.0.traverse(&mut |child: &Self| {
            out.push(NonNull::from(child));
        });
    }

    /// Pop edges from this object for cycle breaking.
    /// Returns extracted child references that were removed from this object (tp_clear).
    /// This is used during garbage collection to break circular references.
    ///
    /// # Safety
    /// - ptr must be a valid pointer to a PyObject
    /// - The caller must have exclusive access (no other references exist)
    /// - This is only safe during GC when the object is unreachable
    pub unsafe fn gc_clear_raw(ptr: *mut Self) -> Vec<PyObjectRef> {
        let mut result = Vec::new();
        let obj = unsafe { &*ptr };

        // 1. Clear payload-specific references (vtable.clear / tp_clear)
        if let Some(clear_fn) = obj.0.vtable.clear {
            unsafe { clear_fn(ptr, &mut result) };
        }

        // 2. Clear dict and member slots (subtype_clear)
        // Detach the dict via Py_CLEAR(*_PyObject_GetDictPtr(self)) — NULL
        // the pointer without clearing dict contents. The dict may still be
        // referenced by other live objects (e.g. function.__globals__).
        let (flags, member_count) = obj.0.read_type_flags();
        let has_ext = flags.contains(&crate::types::PyTypeFlags::HAS_DICT) || member_count > 0;
        if has_ext {
            let self_addr = (ptr as *const u8).addr();
            let ext_ptr = core::ptr::with_exposed_provenance_mut::<ObjExt>(
                self_addr.wrapping_sub(EXT_OFFSET),
            );
            let ext = unsafe { &mut *ext_ptr };
            if flags.contains(&crate::types::PyTypeFlags::HAS_DICT)
                && let Some(dict_ref) = ext.dict.replace(None)
            {
                result.push(dict_ref.into());
            }
            for slot in obj.0.slot_cells() {
                if let Some(val) = slot.store(None) {
                    result.push(val);
                }
            }
        }

        result
    }

    /// Clear this object for cycle breaking (tp_clear).
    /// This version takes &self but should only be called during GC
    /// when exclusive access is guaranteed.
    ///
    /// # Safety
    /// - The caller must guarantee exclusive access (no other references exist)
    /// - This is only safe during GC when the object is unreachable
    pub unsafe fn gc_clear(&self) -> Vec<PyObjectRef> {
        // SAFETY: During GC collection, this object is unreachable (gc_refs == 0),
        // meaning no other code has a reference to it. The only references are
        // internal cycle references which we're about to break.
        unsafe { Self::gc_clear_raw(self as *const _ as *mut Self) }
    }

    /// Check if this object has clear capability (tp_clear)
    // Py_TPFLAGS_HAVE_GC types have tp_clear
    pub fn gc_has_clear(&self) -> bool {
        self.0.vtable.clear.is_some()
            || self
                .0
                .read_type_flags()
                .0
                .contains(&crate::types::PyTypeFlags::HAS_DICT)
            || self.0.read_type_flags().1 > 0
    }
}

impl<'a, T: PyPayload> From<&'a Py<T>> for &'a PyObject {
    #[inline(always)]
    fn from(py_ref: &'a Py<T>) -> Self {
        py_ref.as_object()
    }
}

impl fmt::Debug for PyObject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // SAFETY: the vtable contains functions that accept payload types that always match up
        // with the payload of the object
        unsafe { (self.0.vtable.debug)(self, f) }
    }
}

const STACKREF_BORROW_TAG: usize = 1;

/// A tagged stack reference to a Python object.
///
/// Uses the lowest bit of the pointer to distinguish owned vs borrowed:
/// - bit 0 = 0 → **owned**: refcount was incremented; Drop will decrement.
/// - bit 0 = 1 → **borrowed**: no refcount change; Drop is a no-op.
///
/// Same size as `PyObjectRef` (one pointer-width).  `PyObject` is at least
/// 8-byte aligned, so the low bit is always available for tagging.
///
/// Uses `NonZeroUsize` so that `Option<PyStackRef>` has the same size as
/// `PyStackRef` via niche optimization (matching `Option<PyObjectRef>`).
///
/// # The borrow invariant
///
/// A borrowed entry keeps no strong count of its own, so something else has to
/// keep the object alive for as long as the entry sits on the value stack.
/// Two producers create them, each with its own reason:
///
/// * `LOAD_SMALL_INT` and friends borrow objects the `Context` owns for the
///   whole life of the interpreter, so nothing can free them.
/// * `LOAD_FAST_BORROW` borrows the object in a fastlocals slot of the frame
///   that is executing. The slot holds the strong count. The codegen pass
///   `optimize_load_fast` (`crates/codegen/src/ir.rs`, a port of CPython's
///   `flowgraph.c`) only rewrites `LOAD_FAST` into `LOAD_FAST_BORROW` when it
///   can prove, over the basic block, that the pushed entry is consumed before
///   anything stores to or deletes that local, and before the entry could be
///   stored into the local itself.
///
/// Three rules keep the runtime side of that bargain:
///
/// 1. Anything that makes a borrowed entry outlive the block it was pushed in
///    must promote it first (`LocalsPlus::promote_stack`, run at every yield
///    point). A frame that suspends keeps its own fastlocals, so this is
///    belt-and-braces, but a stack that is copied out of the frame is not.
/// 2. The cycle collector must not count a borrowed entry as an edge; see
///    `Traverse for PyStackRef`.
/// 3. Anything that overwrites a fastlocals slot from outside the eval loop --
///    `frame.f_locals` write-back -- must keep the displaced value alive
///    (`f_overwritten_fast_locals`) rather than dropping it in place.
#[repr(transparent)]
pub struct PyStackRef {
    bits: NonZeroUsize,
}

impl PyStackRef {
    /// Create an owned stack reference, consuming the `PyObjectRef`.
    /// Refcount is NOT incremented — ownership is transferred.
    #[inline(always)]
    #[must_use]
    pub fn new_owned(obj: PyObjectRef) -> Self {
        let ptr = obj.into_raw();
        let bits = ptr.as_ptr() as usize;
        debug_assert!(
            bits & STACKREF_BORROW_TAG == 0,
            "PyObject pointer must be aligned"
        );
        Self {
            // SAFETY: valid PyObject pointers are never null
            bits: unsafe { NonZeroUsize::new_unchecked(bits) },
        }
    }

    /// Create a borrowed stack reference from a `&PyObject`.
    ///
    /// # Safety
    /// The caller must guarantee that the pointed-to object lives at least as
    /// long as this `PyStackRef`.  In practice the compiler guarantees that
    /// borrowed refs are consumed within the same basic block, before any
    /// `STORE_FAST`/`DELETE_FAST` could overwrite the source slot.
    #[inline(always)]
    pub unsafe fn new_borrowed(obj: &PyObject) -> Self {
        let bits = (obj as *const PyObject as usize) | STACKREF_BORROW_TAG;
        Self {
            // SAFETY: valid PyObject pointers are never null, and ORing with 1 keeps it non-zero
            bits: unsafe { NonZeroUsize::new_unchecked(bits) },
        }
    }

    /// Whether this is a borrowed (non-owning) reference.
    #[inline(always)]
    #[must_use]
    pub fn is_borrowed(&self) -> bool {
        self.bits.get() & STACKREF_BORROW_TAG != 0
    }

    /// Get a `&PyObject` reference.  Works for both owned and borrowed.
    #[inline(always)]
    #[must_use]
    pub fn as_object(&self) -> &PyObject {
        unsafe { &*((self.bits.get() & !STACKREF_BORROW_TAG) as *const PyObject) }
    }

    /// Convert to an owned `PyObjectRef`.
    ///
    /// * If **borrowed** → increments refcount, forgets self.
    /// * If **owned** → reconstructs `PyObjectRef` from the raw pointer, forgets self.
    #[inline(always)]
    #[must_use]
    pub fn to_pyobj(self) -> PyObjectRef {
        let obj = if self.is_borrowed() {
            self.as_object().to_owned() // inc refcount
        } else {
            let ptr = unsafe { NonNull::new_unchecked(self.bits.get() as *mut PyObject) };
            unsafe { PyObjectRef::from_raw(ptr) }
        };
        core::mem::forget(self); // don't run Drop
        obj
    }

    /// Promote a borrowed ref to owned **in place** (increments refcount,
    /// clears the borrow tag).  No-op if already owned.
    #[inline(always)]
    pub fn promote(&mut self) {
        if self.is_borrowed() {
            self.as_object().0.ref_count.inc();
            // SAFETY: clearing the low bit of a non-null pointer keeps it non-zero
            self.bits =
                unsafe { NonZeroUsize::new_unchecked(self.bits.get() & !STACKREF_BORROW_TAG) };
        }
    }
}

impl Drop for PyStackRef {
    #[inline]
    fn drop(&mut self) {
        if !self.is_borrowed() {
            // Owned: decrement refcount (potentially deallocate).
            let ptr = unsafe { NonNull::new_unchecked(self.bits.get() as *mut PyObject) };
            drop(unsafe { PyObjectRef::from_raw(ptr) });
        }
        // Borrowed: nothing to do.
    }
}

impl core::ops::Deref for PyStackRef {
    type Target = PyObject;

    #[inline(always)]
    fn deref(&self) -> &PyObject {
        self.as_object()
    }
}

impl Clone for PyStackRef {
    /// Cloning always produces an **owned** reference (increments refcount).
    #[inline(always)]
    fn clone(&self) -> Self {
        Self::new_owned(self.as_object().to_owned())
    }
}

impl fmt::Debug for PyStackRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_borrowed() {
            write!(f, "PyStackRef(borrowed, ")?;
        } else {
            write!(f, "PyStackRef(owned, ")?;
        }
        self.as_object().fmt(f)?;
        write!(f, ")")
    }
}

cfg_select! {
    feature = "threading" => {
        unsafe impl Send for PyStackRef {}
        unsafe impl Sync for PyStackRef {}
    }
    _ => {}
}

// Ensure Option<PyStackRef> uses niche optimization and matches Option<PyObjectRef> in size
const _: () = assert!(
    core::mem::size_of::<Option<PyStackRef>>() == core::mem::size_of::<Option<PyObjectRef>>()
);
const _: () =
    assert!(core::mem::size_of::<Option<PyStackRef>>() == core::mem::size_of::<PyStackRef>());

impl<T: PyPayload> Py<T> {
    pub fn downgrade(
        &self,
        callback: Option<PyObjectRef>,
        vm: &VirtualMachine,
    ) -> PyResult<PyWeakRef<T>> {
        Ok(PyWeakRef {
            weak: self.as_object().downgrade(callback, vm)?,
            _marker: PhantomData,
        })
    }

    #[inline]
    pub fn payload(&self) -> &T {
        &self.payload
    }

    /// Recover the object pointer from a pointer to its `payload` field.
    ///
    /// # Safety
    /// `payload` must point to the `payload` of a live `Py<T>` (e.g. a `&T`
    /// obtained by dereferencing a `Py<T>`), and the object must outlive the
    /// returned pointer's use.
    #[inline]
    #[cfg_attr(not(feature = "threading"), allow(dead_code))]
    pub(crate) unsafe fn from_payload_ptr(payload: *const T) -> *const Self {
        let offset = core::mem::offset_of!(Self, payload);
        unsafe { (payload as *const u8).sub(offset) as *const Self }
    }
}

impl<T: PyRefTarget<Target = Self>> ToOwned for Py<T> {
    type Owned = PyRef<T>;

    #[inline(always)]
    fn to_owned(&self) -> Self::Owned {
        self.ref_count.inc();
        PyRef {
            ptr: NonNull::from(self).cast(),
            marker: PhantomData,
        }
    }
}

impl<T> Deref for Py<T> {
    type Target = T;

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        &self.payload
    }
}

impl<T: PyPayload> Borrow<PyObject> for Py<T> {
    #[inline(always)]
    fn borrow(&self) -> &PyObject {
        unsafe { &*(self as *const Self as *const PyObject) }
    }
}

impl<T> core::hash::Hash for Py<T>
where
    T: core::hash::Hash + PyPayload,
{
    #[inline]
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.deref().hash(state)
    }
}

impl<T> PartialEq for Py<T>
where
    T: PartialEq + PyPayload,
{
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.deref().eq(&**other)
    }
}

impl<T> Eq for Py<T> where T: Eq + PyPayload {}

impl<T> AsRef<PyObject> for Py<T>
where
    T: PyPayload,
{
    #[inline(always)]
    fn as_ref(&self) -> &PyObject {
        self.borrow()
    }
}

impl<T: PyPayload + core::fmt::Debug> fmt::Debug for Py<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (**self).fmt(f)
    }
}

mod ref_target_sealed {
    pub trait Sealed {}
    impl<T: super::PyPayload> Sealed for T {}
    impl Sealed for super::PyObject {}
    impl Sealed for crate::builtins::set::PyAnySet {}
    impl Sealed for crate::builtins::PyAnyDict {}
    impl<T: super::PyTypedRefTarget> Sealed for super::PyTuple<super::PyRef<T>> {}
}

/// Selects the borrowed view of a Python reference.
///
/// Payloads borrow `Py<T>`; `PyObject` borrows the erased object itself.
/// This trait is sealed so safe code cannot choose an unrelated layout.
/// Typed tuples are immutable views of the ordinary tuple allocation.
/// Internal union views borrow an erased header and dispatch on the payload;
/// they must not assume that their alternative payloads have the same layout.
///
/// An arbitrary borrowed layout cannot be registered by downstream code:
///
/// ```compile_fail
/// use rustpython_vm::object::PyRefTarget;
/// struct Unrelated;
/// impl PyRefTarget for Unrelated {
///     type Target = u8;
/// }
/// ```
pub trait PyRefTarget: ref_target_sealed::Sealed {
    type Target;
}

impl<T: PyPayload> PyRefTarget for T {
    type Target = Py<T>;
}

impl PyRefTarget for PyObject {
    type Target = Self;
}

/// A non-erased reference target that can be an element of a typed tuple view.
///
/// This is sealed through [`PyRefTarget`]. Payloads, registered union views and
/// recursively typed tuples qualify; `PyObject` does not, since ordinary tuples
/// already implement [`PyPayload`]. This marker selects a layout, not a runtime
/// type check: checked element conversion still requires
/// [`crate::convert::TransmuteFromObject`].
pub trait PyTypedRefTarget: PyRefTarget {}

impl<T: PyRefTarget<Target = Py<T>>> PyTypedRefTarget for T {}
impl PyTypedRefTarget for crate::builtins::set::PyAnySet {}
impl PyTypedRefTarget for crate::builtins::PyAnyDict {}

impl PyRefTarget for crate::builtins::PyAnyDict {
    type Target = Self;
}

impl PyRefTarget for crate::builtins::set::PyAnySet {
    type Target = Self;
}

impl<T: PyTypedRefTarget> PyRefTarget for PyTuple<PyRef<T>> {
    type Target = Py<Self>;
}

/// A reference to a Python object.
///
/// Note that a `PyRef<T>` can only deref to a shared / immutable reference.
/// It is the payload type's responsibility to handle (possibly concurrent)
/// mutability with locks or concurrent data structures if required.
///
/// A `PyRef<T>` can be directly returned from a built-in function to handle
/// situations (such as when implementing in-place methods such as `__iadd__`)
/// where a reference to the same object must be returned.
#[repr(transparent)]
pub struct PyRef<T> {
    ptr: NonNull<PyObject>,
    // Preserve the variance and auto traits of the former typed pointer.
    marker: PhantomData<NonNull<Py<T>>>,
}

cfg_select! {
    feature = "threading" => {
        unsafe impl<T> Send for PyRef<T> {}
        unsafe impl<T> Sync for PyRef<T> {}
    }
    _ => {}
}

impl<T> fmt::Debug for PyRef<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_ref().fmt(f)
    }
}

impl<T> Drop for PyRef<T> {
    #[inline]
    fn drop(&mut self) {
        if unsafe { self.ptr.as_ref() }.0.ref_count.dec() {
            unsafe { PyObject::drop_slow(self.ptr) }
        }
    }
}

impl<T> Clone for PyRef<T> {
    #[inline(always)]
    fn clone(&self) -> Self {
        unsafe { self.ptr.as_ref() }.0.ref_count.inc();
        Self {
            ptr: self.ptr,
            marker: PhantomData,
        }
    }
}

impl<T: PyRefTarget> PyRef<T> {
    /// Transfers ownership from an erased reference to a registered view.
    ///
    /// # Safety
    /// The object must satisfy all invariants of `T::Target`, including its
    /// payload restrictions. Registering a target establishes its layout only;
    /// the caller must validate this particular object before the transfer.
    #[inline]
    pub(crate) unsafe fn from_object_unchecked(object: PyObjectRef) -> Self {
        let object = ManuallyDrop::new(object);
        Self {
            ptr: object.ptr,
            marker: PhantomData,
        }
    }
}

impl<T> PyRef<T> {
    /// Erases the borrowed view, transferring the existing strong reference.
    #[inline]
    #[must_use]
    pub fn into_object(self) -> PyObjectRef {
        let object = ManuallyDrop::new(self);
        PyObjectRef {
            ptr: object.ptr,
            marker: PhantomData,
        }
    }
}

impl<T: PyPayload> PyRef<T> {
    #[inline(always)]
    pub(super) const fn into_non_null(self) -> NonNull<Py<T>> {
        let ptr = self.ptr.cast();
        core::mem::forget(self);
        ptr
    }

    /// # Safety
    /// The raw pointer must point to a valid `Py<T>` object
    #[must_use]
    #[inline(always)]
    pub const unsafe fn from_non_null(ptr: NonNull<Py<T>>) -> Self {
        Self {
            ptr: ptr.cast(),
            marker: PhantomData,
        }
    }

    /// # Safety
    /// The raw pointer must point to a valid `Py<T>` object
    #[inline(always)]
    pub const unsafe fn from_raw(raw: *const Py<T>) -> Self {
        unsafe { Self::from_non_null(NonNull::new_unchecked(raw as *mut _)) }
    }

    /// Safety: payload type of `obj` must be `T`
    #[inline(always)]
    unsafe fn from_obj_unchecked(obj: PyObjectRef) -> Self {
        debug_assert!(obj.downcast_ref::<T>().is_some());
        // SAFETY: the caller guarantees the payload type.
        unsafe { Self::from_object_unchecked(obj) }
    }

    #[must_use]
    pub const fn leak(pyref: Self) -> &'static Py<T> {
        let ptr = pyref.ptr.cast::<Py<T>>();
        core::mem::forget(pyref);
        unsafe { ptr.as_ref() }
    }
}

impl<T: PyPayload + crate::object::MaybeTraverse + core::fmt::Debug> PyRef<T> {
    /// Allocate an object of class `typ` that holds `payload`.
    ///
    /// Prefer [`PyPayload::into_ref`], which uses the class of `T`, or
    /// [`PyPayload::into_ref_with_type`], which checks the class.
    ///
    /// # Safety
    /// `T` must be the payload that `typ` promises: `typ` is `T::class` or a
    /// subclass of it that adds no native payload. Downcasts trust the class of
    /// an object, so a class that promises a larger or different payload makes
    /// them read memory that was never allocated.
    #[inline(always)]
    pub unsafe fn new_ref(
        payload: T,
        typ: crate::builtins::PyTypeRef,
        dict: Option<PyDictRef>,
    ) -> Self {
        // SAFETY: forwarded from the caller.
        unsafe { Self::new_ref_impl(payload, typ, dict, true, true) }
    }

    /// Allocate without putting the object on a GC list.
    ///
    /// For objects every interpreter shares, such as static types and the tuples
    /// they own, and for objects allocated before the interpreter that will own
    /// them is current.
    ///
    /// # Safety
    /// Same as [`PyRef::new_ref`].
    #[inline(always)]
    pub(crate) unsafe fn new_ref_untracked(
        payload: T,
        typ: crate::builtins::PyTypeRef,
        dict: Option<PyDictRef>,
    ) -> Self {
        // SAFETY: forwarded from the caller.
        unsafe { Self::new_ref_impl(payload, typ, dict, false, false) }
    }

    /// Allocate and track internal storage without running collection during
    /// publication. The next ordinary tracked allocation still checks thresholds.
    ///
    /// # Safety
    /// Same as [`PyRef::new_ref`].
    #[cfg(all(
        feature = "host_env",
        any(
            target_os = "linux",
            target_os = "macos",
            target_os = "windows",
            target_os = "android"
        ),
        not(any(target_env = "musl", target_env = "sgx"))
    ))]
    pub(crate) unsafe fn new_ref_without_collection(
        payload: T,
        typ: crate::builtins::PyTypeRef,
        dict: Option<PyDictRef>,
    ) -> Self {
        // SAFETY: forwarded from the caller.
        unsafe { Self::new_ref_impl(payload, typ, dict, false, true) }
    }

    /// # Safety
    /// Same as [`PyRef::new_ref`].
    #[inline(always)]
    unsafe fn new_ref_impl(
        payload: T,
        typ: crate::builtins::PyTypeRef,
        dict: Option<PyDictRef>,
        allow_collection: bool,
        allow_tracking: bool,
    ) -> Self {
        let has_dict = dict.is_some();
        let is_heaptype = typ.heaptype_ext.is_some();
        let track = allow_tracking
            && !T::NEW_REF_UNTRACKED
            && (has_dict || is_heaptype || (T::HAS_TRAVERSE && payload.needs_gc(&typ)));

        // Try to reuse from freelist (no dict, no heaptype)
        let cached = if !has_dict && !is_heaptype {
            unsafe { T::freelist_pop(&payload) }
        } else {
            None
        };

        let ptr = if let Some(cached) = cached {
            let inner = cached.as_ptr() as *mut Py<T>;
            unsafe {
                core::ptr::write(&mut (*inner).ref_count, RefCount::new());
                (*inner).gc_bits.store(0, Ordering::Relaxed);
                core::ptr::drop_in_place(&mut (*inner).payload);
                core::ptr::write(&mut (*inner).payload, payload);
                // Freelist only stores exact base types (push-side filter),
                // but subtypes sharing the same Rust payload (e.g. structseq)
                // may pop entries. Update typ if it differs.
                let cached_typ: *const Py<PyType> = &*(*inner).typ;
                if core::ptr::eq(cached_typ, &*typ) {
                    drop(typ);
                } else {
                    let _old = (*inner).typ.swap(typ);
                }
            }
            unsafe { NonNull::new_unchecked(inner.cast::<Py<T>>()) }
        } else {
            let inner = Py::new(payload, typ, dict);
            unsafe { NonNull::new_unchecked(inner.cast::<Py<T>>()) }
        };

        // Track object if:
        // - HAS_TRAVERSE is true and the payload needs cyclic GC, OR
        // - has instance dict (user-defined class instances), OR
        // - heap type (all heap type instances are GC-tracked, like Py_TPFLAGS_HAVE_GC)
        // unless the payload opts out via NEW_REF_UNTRACKED (e.g. call frames,
        // which are tracked lazily only on escape).
        if track {
            // Tracks under the interpreter running now and, when allowed,
            // collects if this allocation pushed gen0 past its threshold.
            unsafe {
                crate::gc_state::track_new_object_impl(ptr.cast(), allow_collection);
            }
        }

        Self {
            ptr: ptr.cast(),
            marker: PhantomData,
        }
    }

    #[inline(always)]
    pub(crate) fn new_exact_ref(payload: T, ctx: &crate::vm::Context) -> Self {
        let class = T::class(ctx);
        debug_assert!(class.heaptype_ext.is_none());
        debug_assert!(
            !class
                .slots
                .flags
                .has_feature(crate::types::PyTypeFlags::HAS_DICT)
        );
        let track = !T::NEW_REF_UNTRACKED && T::HAS_TRAVERSE && payload.needs_gc(class);
        let ptr = if let Some(cached) = unsafe { T::freelist_pop(&payload) } {
            let inner = cached.cast::<Py<T>>().as_ptr();
            unsafe {
                debug_assert!(core::ptr::eq(&*(*inner).typ, class));
                core::ptr::write(&mut (*inner).ref_count, RefCount::new());
                (*inner).gc_bits.store(0, Ordering::Relaxed);
                core::ptr::drop_in_place(&mut (*inner).payload);
                core::ptr::write(&mut (*inner).payload, payload);
            }
            cached
        } else {
            let inner = Py::new(payload, class.to_owned(), None);
            unsafe { NonNull::new_unchecked(inner.cast::<PyObject>()) }
        };
        if track {
            unsafe {
                crate::gc_state::track_new_object(ptr.cast());
            }
        }
        Self {
            ptr: ptr.cast(),
            marker: PhantomData,
        }
    }
}

impl<T: crate::class::PySubclass + core::fmt::Debug> PyRef<T>
where
    T::Base: core::fmt::Debug,
{
    /// Converts this reference to the base type (ownership transfer).
    #[inline]
    #[must_use]
    pub fn into_base(self) -> PyRef<T::Base> {
        // PySubclass establishes the physical prefix; Python may have changed
        // the object's class or MRO since this typed reference was constructed.
        let ptr = self.ptr.cast();
        core::mem::forget(self);
        PyRef {
            ptr,
            marker: PhantomData,
        }
    }

    /// Converts `PyRef<T>` to `PyRef<U>` where U is a native ancestor of T.
    ///
    /// See [`Py::upcast_ref`].
    #[inline]
    #[must_use]
    pub fn upcast<U: PyPayload + PyClassDef>(self) -> PyRef<U>
    where
        T: PyClassDef,
    {
        assert_native_ancestor::<T, U>();
        // The Python class or MRO may have changed since this typed reference
        // was constructed, but the native prefix has not.
        let ptr = self.ptr.cast();
        core::mem::forget(self);
        PyRef {
            ptr,
            marker: PhantomData,
        }
    }
}

impl<T: crate::class::PySubclass> Py<T> {
    /// Converts `&Py<T>` to `&Py<T::Base>`.
    #[inline]
    pub fn to_base(&self) -> &Py<T::Base> {
        // SAFETY: PySubclass guarantees a valid base prefix with matching
        // payload offsets and compatible object alignment.
        unsafe { &*(self as *const Self as *const Py<T::Base>) }
    }

    /// Converts `&Py<T>` to `&Py<U>` where U is a native ancestor of T.
    ///
    /// The native bases of T decide this, independently of the Python MRO.
    ///
    /// # Panics
    /// Panics if U is not a native ancestor of T. The answer depends only on
    /// the two types, so a valid conversion has no check left at run time.
    #[inline]
    pub fn upcast_ref<U: PyPayload + PyClassDef>(&self) -> &Py<U>
    where
        T: PyClassDef,
    {
        assert_native_ancestor::<T, U>();
        // SAFETY: U is a native ancestor of T, so its payload is a prefix of T
        // with the same payload offset and a compatible alignment.
        unsafe { &*(self as *const Self as *const Py<U>) }
    }
}

#[inline(always)]
fn assert_native_ancestor<T: PyPayload + PyClassDef, U: PyPayload + PyClassDef>() {
    assert!(
        T::PAYLOAD_TYPE_ID == U::PAYLOAD_TYPE_ID && is_native_ancestor::<T, U>(),
        "invalid native upcast"
    );
}

/// Whether U is T or one of the bases declared by T and its bases.
#[inline]
fn is_native_ancestor<T: PyClassDef, U: PyClassDef>() -> bool {
    let typeid = TypeId::of::<T>();
    typeid == TypeId::of::<U>()
        // The base of `object` is itself.
        || (typeid != TypeId::of::<T::Base>() && is_native_ancestor::<T::Base, U>())
}

impl<T> Borrow<PyObject> for PyRef<T> {
    #[inline(always)]
    fn borrow(&self) -> &PyObject {
        unsafe { self.ptr.as_ref() }
    }
}

impl<T> AsRef<PyObject> for PyRef<T> {
    #[inline(always)]
    fn as_ref(&self) -> &PyObject {
        self.borrow()
    }
}

impl<T: PyRefTarget<Target = Py<T>>> From<PyRef<T>> for PyObjectRef {
    #[inline]
    fn from(value: PyRef<T>) -> Self {
        value.into_object()
    }
}

impl<T: PyRefTarget<Target = Py<T>>> Borrow<Py<T>> for PyRef<T> {
    #[inline(always)]
    fn borrow(&self) -> &Py<T> {
        self
    }
}

impl<T: PyRefTarget<Target = Py<T>>> AsRef<Py<T>> for PyRef<T> {
    #[inline(always)]
    fn as_ref(&self) -> &Py<T> {
        self
    }
}

impl<T: PyRefTarget> Deref for PyRef<T> {
    type Target = T::Target;

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        unsafe { self.ptr.cast::<T::Target>().as_ref() }
    }
}

impl<T> core::hash::Hash for PyRef<T>
where
    T: core::hash::Hash + PyPayload,
{
    #[inline]
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.deref().hash(state)
    }
}

impl<T> PartialEq for PyRef<T>
where
    T: PartialEq + PyPayload,
{
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.deref().eq(&**other)
    }
}

impl<T> Eq for PyRef<T> where T: Eq + PyPayload {}

#[repr(transparent)]
pub struct PyWeakRef<T: PyPayload> {
    weak: PyRef<PyWeak>,
    _marker: PhantomData<T>,
}

impl<T: PyPayload> PyWeakRef<T> {
    #[must_use]
    pub fn upgrade(&self) -> Option<PyRef<T>> {
        self.weak
            .upgrade()
            // SAFETY: PyWeakRef<T> was always created from a PyRef<T>, so the object is T
            .map(|obj| unsafe { PyRef::from_obj_unchecked(obj) })
    }
}

/// Partially initialize a struct, ensuring that all fields are
/// either given values or explicitly left uninitialized
pub(crate) struct BootstrapTypeHierarchy {
    pub type_type: PyTypeRef,
    pub object_type: PyTypeRef,
    pub tuple_type: PyTypeRef,
    pub weakref_type: PyTypeRef,
    pub empty_tuple: PyTupleRef,
}

pub(crate) fn init_type_hierarchy() -> BootstrapTypeHierarchy {
    use crate::{
        builtins::{object, tuple},
        class::PyClassImpl,
    };
    use core::mem::MaybeUninit;

    static_assertions::assert_eq_size!(MaybeUninit<Py<PyType>>, Py<PyType>);
    static_assertions::assert_eq_align!(MaybeUninit<Py<PyType>>, Py<PyType>);
    static_assertions::assert_eq_size!(MaybeUninit<Py<PyTuple>>, Py<PyTuple>);
    static_assertions::assert_eq_align!(MaybeUninit<Py<PyTuple>>, Py<PyTuple>);

    // All three core type objects are instances of `type`, which has HAS_DICT
    // and HAS_WEAKREF. Their allocations therefore need both prefixes,
    // with the weakref list in front of ObjExt.
    let alloc_type_with_prefixes = || -> *mut Py<PyType> {
        let inner_layout = core::alloc::Layout::new::<MaybeUninit<Py<PyType>>>();
        let ext_layout = core::alloc::Layout::new::<ObjExt>();
        let weakref_layout = core::alloc::Layout::new::<WeakRefList>();

        // [WeakRefList][ObjExt][Py] — the list stays in front of ObjExt.
        let (layout, ext_offset) = weakref_layout.extend(ext_layout).unwrap();
        let (combined, inner_offset) = layout.extend(inner_layout).unwrap();
        let combined = combined.pad_to_align();

        let alloc_ptr = unsafe { alloc::alloc::alloc(combined) };
        if alloc_ptr.is_null() {
            alloc::alloc::handle_alloc_error(combined);
        }
        alloc_ptr.expose_provenance();

        unsafe {
            (alloc_ptr as *mut WeakRefList).write(WeakRefList::new());
            (alloc_ptr.add(ext_offset) as *mut ObjExt).write(ObjExt::new(None, true, false));
            alloc_ptr.add(inner_offset).cast()
        }
    };

    let alloc_tuple =
        || Box::into_raw(Box::new(MaybeUninit::<Py<PyTuple>>::uninit())).cast::<Py<PyTuple>>();

    unsafe fn init_ref_count<T>(ptr: *mut Py<T>) {
        unsafe { ptr::addr_of_mut!((*ptr).ref_count).write(RefCount::new()) };
    }

    unsafe fn initial_ref<T: PyPayload>(ptr: *mut Py<T>) -> PyRef<T> {
        unsafe { PyRef::<T>::from_raw(ptr.cast()) }
    }

    unsafe fn clone_raw_ref<T: PyPayload>(ptr: *mut Py<T>) -> PyRef<T> {
        unsafe { &*ptr::addr_of!((*ptr).ref_count) }.inc();
        unsafe { PyRef::<T>::from_raw(ptr.cast()) }
    }

    unsafe fn into_type_tuple(tuple: PyTupleRef) -> PyTypeTupleRef {
        // SAFETY: PyTypeRef and PyObjectRef have the same layout, and the
        // bootstrap tuples contain only PyType objects.
        unsafe { core::mem::transmute::<PyTupleRef, PyTypeTupleRef>(tuple) }
    }

    unsafe fn init_inner<T>(ptr: *mut Py<T>, typ: PyTypeRef, payload: T)
    where
        T: PyPayload + MaybeTraverse + fmt::Debug,
    {
        unsafe {
            ptr::addr_of_mut!((*ptr).vtable).write(PyObjVTable::of::<T>());
            ptr::addr_of_mut!((*ptr).gc_bits).write(Radium::new(0));
            ptr::addr_of_mut!((*ptr).gc_generation).write(Radium::new(GC_UNTRACKED));
            ptr::addr_of_mut!((*ptr).gc_owner).write(Radium::new(GC_NO_OWNER));
            ptr::addr_of_mut!((*ptr).gc_refs).write(Radium::new(0));
            ptr::addr_of_mut!((*ptr).gc_pointers).write(Pointers::new());
            ptr::addr_of_mut!((*ptr).typ).write(PyAtomicRef::from_ref_without_retag(typ));
            ptr::addr_of_mut!((*ptr).payload).write(payload);
        }
    }

    let type_type_ptr = alloc_type_with_prefixes();
    let object_type_ptr = alloc_type_with_prefixes();
    let tuple_type_ptr = alloc_type_with_prefixes();
    let empty_tuple_ptr = alloc_tuple();
    let type_bases_ptr = alloc_tuple();
    let tuple_bases_ptr = alloc_tuple();

    unsafe {
        init_ref_count(type_type_ptr);
        init_ref_count(object_type_ptr);
        init_ref_count(tuple_type_ptr);
        init_ref_count(empty_tuple_ptr);
        init_ref_count(type_bases_ptr);
        init_ref_count(tuple_bases_ptr);
    }

    // Each initial reference consumes the allocation's initial strong count.
    // Further references are created through clone_raw_ref while the graph is
    // still being assembled and cannot yet be safely dereferenced.
    let type_type = unsafe { initial_ref(type_type_ptr) };
    let object_type = unsafe { initial_ref(object_type_ptr) };
    let tuple_type = unsafe { initial_ref(tuple_type_ptr) };
    let empty_tuple = unsafe { initial_ref(empty_tuple_ptr) };
    let type_bases = unsafe { into_type_tuple(initial_ref(type_bases_ptr)) };
    let tuple_bases = unsafe { into_type_tuple(initial_ref(tuple_bases_ptr)) };

    let type_payload = PyType {
        base: unsafe {
            PyAtomicRef::from_optional_ref_without_retag(Some(clone_raw_ref(object_type_ptr)))
        },
        bases: PyRwLock::new(type_bases),
        mro: PyRwLock::new(vec![unsafe { clone_raw_ref(type_type_ptr) }, unsafe {
            clone_raw_ref(object_type_ptr)
        }]),
        subclasses: PyRwLock::default(),
        attributes: Default::default(),
        slots: PyType::make_slots(),
        heaptype_ext: None,
        static_type_index: core::sync::atomic::AtomicU32::new(PyType::alloc_static_type_index()),
        tp_version_tag: core::sync::atomic::AtomicU32::new(0),
        tp_versions_used: core::sync::atomic::AtomicU16::new(0),
    };
    let object_payload = PyType {
        base: unsafe { PyAtomicRef::from_optional_ref_without_retag(None) },
        bases: PyRwLock::new(unsafe { into_type_tuple(clone_raw_ref(empty_tuple_ptr)) }),
        mro: PyRwLock::new(vec![unsafe { clone_raw_ref(object_type_ptr) }]),
        subclasses: PyRwLock::default(),
        attributes: Default::default(),
        slots: object::PyBaseObject::make_slots(),
        heaptype_ext: None,
        static_type_index: core::sync::atomic::AtomicU32::new(PyType::alloc_static_type_index()),
        tp_version_tag: core::sync::atomic::AtomicU32::new(0),
        tp_versions_used: core::sync::atomic::AtomicU16::new(0),
    };
    let tuple_payload = PyType {
        base: unsafe {
            PyAtomicRef::from_optional_ref_without_retag(Some(clone_raw_ref(object_type_ptr)))
        },
        bases: PyRwLock::new(tuple_bases),
        mro: PyRwLock::new(vec![unsafe { clone_raw_ref(tuple_type_ptr) }, unsafe {
            clone_raw_ref(object_type_ptr)
        }]),
        subclasses: PyRwLock::default(),
        attributes: Default::default(),
        slots: tuple::PyTuple::make_slots(),
        heaptype_ext: None,
        static_type_index: core::sync::atomic::AtomicU32::new(PyType::alloc_static_type_index()),
        tp_version_tag: core::sync::atomic::AtomicU32::new(0),
        tp_versions_used: core::sync::atomic::AtomicU16::new(0),
    };

    let object_element =
        || -> PyObjectRef { unsafe { clone_raw_ref::<PyType>(object_type_ptr) }.into() };
    unsafe {
        init_inner(type_type_ptr, clone_raw_ref(type_type_ptr), type_payload);
        init_inner(
            object_type_ptr,
            clone_raw_ref(type_type_ptr),
            object_payload,
        );
        init_inner(tuple_type_ptr, clone_raw_ref(type_type_ptr), tuple_payload);
        init_inner(
            empty_tuple_ptr,
            clone_raw_ref(tuple_type_ptr),
            PyTuple::new_unchecked(Vec::new().into_boxed_slice()),
        );
        init_inner(
            type_bases_ptr,
            clone_raw_ref(tuple_type_ptr),
            PyTuple::new_unchecked(vec![object_element()].into_boxed_slice()),
        );
        init_inner(
            tuple_bases_ptr,
            clone_raw_ref(tuple_type_ptr),
            PyTuple::new_unchecked(vec![object_element()].into_boxed_slice()),
        );
    }

    PyType::finalize_bootstrap_static(&tuple_type);

    fn register_static(typ: &PyTypeRef) {
        PyType::register_as_managed_static(typ);
    }
    register_static(&type_type);
    register_static(&object_type);
    register_static(&tuple_type);

    let weakref_bases =
        PyTuple::new_ref_typed_untracked(vec![object_type.clone()], tuple_type.clone());
    let weakref_payload = PyType {
        base: Some(object_type.clone()).into(),
        bases: PyRwLock::new(weakref_bases),
        mro: PyRwLock::new(vec![object_type.clone()]),
        subclasses: PyRwLock::default(),
        attributes: Default::default(),
        slots: PyWeak::make_slots(),
        heaptype_ext: None,
        static_type_index: core::sync::atomic::AtomicU32::new(PyType::alloc_static_type_index()),
        tp_version_tag: core::sync::atomic::AtomicU32::new(0),
        tp_versions_used: core::sync::atomic::AtomicU16::new(0),
    };
    // SAFETY: type_type is the class of PyType.
    let weakref_type =
        unsafe { PyRef::new_ref_untracked(weakref_payload, type_type.clone(), None) };
    // weakref's mro is [weakref, object]
    weakref_type.mro.write().insert(0, weakref_type.clone());
    register_static(&weakref_type);

    BootstrapTypeHierarchy {
        type_type,
        object_type,
        tuple_type,
        weakref_type,
        empty_tuple,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct RefProbe(alloc::sync::Arc<core::sync::atomic::AtomicUsize>);

    impl MaybeTraverse for RefProbe {
        fn try_traverse(&self, _traverse_fn: &mut TraverseFn<'_>) {}
    }

    impl PyPayload for RefProbe {
        fn class(ctx: &crate::Context) -> &'static Py<PyType> {
            ctx.types.object_type
        }
    }

    impl Drop for RefProbe {
        fn drop(&mut self) {
            self.0.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
        }
    }

    #[test]
    fn pyref_object_layout_and_views() {
        static_assertions::assert_type_eq_all!(PyObjectRef, PyRef<PyObject>);
        static_assertions::assert_not_impl_any!(PyObject: PyPayload);
        static_assertions::assert_impl_all!(PyRef<core::marker::PhantomPinned>: Unpin);
        static_assertions::assert_eq_size!(
            PyObjectRef,
            NonNull<PyObject>,
            Option<PyObjectRef>,
            PyRef<RefProbe>,
            Option<PyRef<RefProbe>>,
            PyRef<PyTuple<PyRef<RefProbe>>>
        );
        static_assertions::assert_eq_align!(
            PyObjectRef,
            NonNull<PyObject>,
            PyRef<RefProbe>,
            PyRef<PyTuple<PyRef<RefProbe>>>
        );
        #[cfg(feature = "threading")]
        static_assertions::assert_impl_all!(PyRef<PyObject>: Send, Sync);
        #[cfg(not(feature = "threading"))]
        static_assertions::assert_not_impl_any!(PyRef<PyObject>: Send, Sync);

        fn erased_view(reference: &PyRef<PyObject>) -> &PyObject {
            reference
        }
        fn payload_view(reference: &PyRef<RefProbe>) -> &Py<RefProbe> {
            reference
        }
        fn tuple_view(
            reference: &PyRef<PyTuple<PyRef<RefProbe>>>,
        ) -> &Py<PyTuple<PyRef<RefProbe>>> {
            reference
        }
        type NestedTuple = PyTuple<PyRef<PyTuple<PyRef<RefProbe>>>>;
        fn nested_view(reference: &PyRef<NestedTuple>) -> &Py<NestedTuple> {
            reference
        }
        fn covariance<'long: 'short, 'short>(reference: PyRef<&'long ()>) -> PyRef<&'short ()> {
            reference
        }
        fn into_object<T: Into<PyObjectRef>>() {}
        into_object::<PyRef<NestedTuple>>();
        let _ = (
            erased_view,
            payload_view,
            tuple_view,
            nested_view,
            covariance,
        );
    }

    #[test]
    fn pyref_object_ownership_and_raw_roundtrip() {
        let drops = alloc::sync::Arc::new(core::sync::atomic::AtomicUsize::new(0));
        let ctx = crate::Context::genesis();
        let typed = RefProbe(drops.clone()).into_ref(ctx);
        let pointer = typed.as_object() as *const PyObject;
        assert_eq!(typed.as_object().strong_count(), 1);
        let erased: PyRef<PyObject> = typed.clone().into();
        assert_eq!(erased.strong_count(), 2);
        assert!(core::ptr::eq(&*erased, pointer));
        let raw = erased.into_raw();
        assert_eq!(typed.as_object().strong_count(), 2);
        let erased = unsafe { PyRef::<PyObject>::from_raw(raw) };
        let erased = erased.downcast::<crate::builtins::PyBytes>().unwrap_err();
        assert_eq!(erased.strong_count(), 2);
        let restored = erased.downcast::<RefProbe>().unwrap();
        assert!(core::ptr::eq(&*typed, &*restored));
        let raw = restored.into_non_null();
        let restored = unsafe { PyRef::<RefProbe>::from_non_null(raw) };
        drop(typed);
        assert_eq!(restored.as_object().strong_count(), 1);
        assert_eq!(drops.load(core::sync::atomic::Ordering::SeqCst), 0);
        drop(restored);
        assert_eq!(drops.load(core::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn pyref_typed_tuple_erased_storage_drops_once() {
        let ctx = crate::Context::genesis();
        // Both constructors transfer a Vec allocation into erased tuple storage.
        for explicit_type in [false, true] {
            let drops = alloc::sync::Arc::new(core::sync::atomic::AtomicUsize::new(0));
            let item = RefProbe(drops.clone()).into_ref(ctx);
            let mut elements = Vec::with_capacity(4);
            elements.push(item.clone());
            let tuple = if explicit_type {
                PyTuple::new_ref_typed_untracked(elements, ctx.types.tuple_type.to_owned())
            } else {
                PyTuple::new_ref_typed(elements, ctx)
            };
            assert_eq!(tuple.as_slice()[0].as_object().strong_count(), 2);
            let copy = (*tuple).to_owned();
            let object: PyObjectRef = tuple.into();
            let untyped = copy.into_untyped();
            assert_eq!(object.strong_count(), 2);
            assert!(core::ptr::eq(untyped.as_object(), &*object));
            assert_eq!(untyped.as_slice()[0].strong_count(), 2);
            drop(object);
            drop(item);
            assert_eq!(drops.load(core::sync::atomic::Ordering::SeqCst), 0);
            drop(untyped);
            assert_eq!(drops.load(core::sync::atomic::Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn native_downcasts_validate_the_allocation() {
        use crate::{
            builtins::builtin_func::{PyNativeFunction, PyNativeMethod},
            class::PyClassImpl,
            function::{ItemDoc, PyMethodDef, PyMethodFlags},
        };

        #[pyclass(module = false, name = "AllocationBase")]
        #[derive(Debug, PyPayload)]
        struct AllocationBase {
            value: usize,
        }

        #[pyclass(flags(BASETYPE))]
        impl AllocationBase {}

        #[pyclass(module = false, name = "AllocationDerived", base = AllocationBase)]
        #[derive(Debug)]
        struct AllocationDerived {
            base: AllocationBase,
            value: usize,
        }

        #[pyclass]
        impl AllocationDerived {}

        crate::Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let _ = AllocationBase::make_static_type();
            let derived = AllocationDerived::make_static_type();
            // A class reference does not enlarge the allocated Rust payload.
            assert!(
                AllocationBase { value: 5 }
                    .into_ref_with_type(vm, derived.clone())
                    .is_err()
            );
            let base = AllocationBase { value: 5 }.into_ref(&vm.ctx);
            assert!(!base.as_object().downcastable::<AllocationDerived>());
            let actual = AllocationDerived {
                base: AllocationBase { value: 5 },
                value: 17,
            }
            .into_ref_with_type(vm, derived)
            .unwrap();
            assert_eq!(
                actual
                    .as_object()
                    .downcast_ref::<AllocationDerived>()
                    .unwrap()
                    .value,
                17
            );
            assert_eq!(
                actual
                    .as_object()
                    .downcast_ref::<AllocationBase>()
                    .unwrap()
                    .value,
                5
            );

            const METHOD: PyMethodDef = PyMethodDef::new_const(
                "identity",
                |value: PyObjectRef| value,
                PyMethodFlags::METHOD,
                ItemDoc::NONE,
            );
            let function = METHOD.build_function(&vm.ctx);
            // CFunction and CMethod have distinct Python classes and Rust layouts.
            assert!(!function.as_object().downcastable::<PyNativeMethod>());
            assert!(
                function
                    .as_object()
                    .downcast_ref_if_exact::<PyNativeMethod>(vm)
                    .is_none()
            );
            assert!(
                function
                    .as_object()
                    .to_owned()
                    .downcast_exact::<PyNativeMethod>(vm)
                    .is_err()
            );
            let method =
                METHOD.build_bound_method(&vm.ctx, vm.ctx.none(), vm.ctx.types.object_type);
            assert!(method.as_object().downcastable::<PyNativeMethod>());
            assert!(method.as_object().downcastable::<PyNativeFunction>());
        });
    }

    #[test]
    fn exact_downcast_validates_a_payload_that_narrows_its_class() {
        use crate::builtins::{PyStr, PyUtf8Str};
        use crate::common::wtf8::{CodePoint, Wtf8Buf};

        crate::Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let utf8 = vm.ctx.new_str("a");
            let mut wtf8 = Wtf8Buf::new();
            wtf8.push(CodePoint::from_u32(0xd800).unwrap());
            let surrogate = vm.ctx.new_str(wtf8);
            for (string, is_utf8) in [(utf8, true), (surrogate, false)] {
                let obj = string.as_object();
                assert!(obj.downcast_ref_if_exact::<PyStr>(vm).is_some());
                let exact = obj.downcast_ref_if_exact::<PyUtf8Str>(vm);
                assert_eq!(exact.is_some(), is_utf8);
                let exact = obj.to_owned().downcast_exact::<PyUtf8Str>(vm);
                assert_eq!(exact.is_ok(), is_utf8);
            }
        });
    }

    #[test]
    fn owning_exact_downcast_validates_a_payload_that_borrows_its_class() {
        crate::Interpreter::without_stdlib(Default::default()).enter(|vm| {
            // RefProbe::class is `object`, which does not promise a RefProbe.
            let object = vm
                .ctx
                .new_base_object(vm.ctx.types.object_type.to_owned(), None);
            assert!(object.downcast_exact::<RefProbe>(vm).is_err());
        });
    }

    #[test]
    fn native_upcasts_ignore_python_mro() {
        use crate::exceptions::types::{PyException, PyUnicodeError};
        use core::panic::AssertUnwindSafe;
        use std::panic::catch_unwind;

        crate::Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let class = vm.ctx.new_class(
                None,
                "HiddenOSErrorBase",
                vm.ctx.exceptions.os_error.to_owned(),
                Default::default(),
            );
            let marker: PyObjectRef = vm.ctx.new_int(42).into();
            let error = vm.new_os_subtype_error(class.clone(), None, marker.clone());
            // A custom MRO can omit native bases without changing the allocation.
            *class.mro.write() = vec![class.clone(), vm.ctx.types.object_type.to_owned()];
            assert!(!error.as_object().downcastable::<PyException>());

            let base = error.upcast_ref::<PyException>();
            assert!(base.as_object().is(error.as_object()));
            assert!(base.to_base().get_arg(0).unwrap().is(&marker));
            let base = error.clone().upcast::<PyException>();
            assert!(base.as_object().is(error.as_object()));
            assert!(base.into_base().get_arg(0).unwrap().is(&marker));

            // Both exception payloads share PAYLOAD_TYPE_ID, but not their layout.
            assert!(
                catch_unwind(AssertUnwindSafe(|| error.upcast_ref::<PyUnicodeError>())).is_err()
            );
            assert!(catch_unwind(AssertUnwindSafe(|| error.upcast::<PyUnicodeError>())).is_err());
        });
    }

    #[test]
    fn native_base_conversions_ignore_python_mro() {
        crate::Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let class = vm.ctx.new_class(
                None,
                "HiddenOSErrorBase",
                vm.ctx.exceptions.os_error.to_owned(),
                Default::default(),
            );
            let marker: PyObjectRef = vm.ctx.new_int(42).into();
            let error = vm.new_os_subtype_error(class.clone(), None, marker.clone());
            // A custom MRO can omit native bases without changing the allocation.
            *class.mro.write() = vec![class.clone(), vm.ctx.types.object_type.to_owned()];
            assert!(
                !error
                    .as_object()
                    .downcastable::<crate::exceptions::types::PyException>()
            );

            assert!(error.to_base().to_base().get_arg(0).unwrap().is(&marker));
            assert!(
                error
                    .into_base()
                    .into_base()
                    .get_arg(0)
                    .unwrap()
                    .is(&marker)
            );
        });
    }

    #[test]
    fn native_type_basicsize_includes_payload_padding() {
        use crate::class::PyClassDef;

        #[pyclass(module = false, name = "PaddedPayload")]
        #[derive(Debug, PyPayload)]
        #[repr(align(64))]
        struct PaddedPayload;

        #[pyclass]
        impl PaddedPayload {}

        assert_eq!(
            PaddedPayload::BASICSIZE,
            core::mem::size_of::<Py<PaddedPayload>>()
        );
    }

    #[test]
    fn native_subclass_inherits_getter_with_mixed_field_sizes() {
        use crate::class::PyClassImpl;

        #[pyclass(module = false, name = "LayoutBase")]
        #[derive(Debug, PyPayload)]
        // Keep the base and derived payload aligned alike on 32-bit targets too.
        #[repr(align(8))]
        struct LayoutBase {
            value: PyObjectRef,
        }

        #[pyclass(flags(BASETYPE))]
        impl Py<LayoutBase> {
            #[pygetset]
            fn value(&self) -> PyObjectRef {
                self.value.clone()
            }
        }

        #[pyclass(module = false, name = "LayoutDerived", base = LayoutBase)]
        #[derive(Debug)]
        struct LayoutDerived {
            base: LayoutBase,
            extra: Option<u64>,
        }

        #[pyclass]
        impl LayoutDerived {
            #[pygetset]
            fn extra(zelf: &Py<Self>) -> Option<u64> {
                zelf.extra
            }
        }

        assert_eq!(core::mem::offset_of!(LayoutDerived, base), 0);
        crate::Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let _ = LayoutBase::make_static_type();
            let _ = LayoutDerived::make_static_type();
            let value: PyObjectRef = vm.ctx.new_int(42).into();
            let obj = vm.new_pyobj(LayoutDerived {
                base: LayoutBase {
                    value: value.clone(),
                },
                extra: Some(99),
            });
            assert!(obj.get_attr("value", vm).unwrap().is(&value));
            assert_eq!(
                obj.get_attr("extra", vm)
                    .unwrap()
                    .try_to_value::<u64>(vm)
                    .unwrap(),
                99
            );
        });
    }

    #[test]
    fn clear_reuses_storage_and_preserves_existing_edges() {
        use crate::builtins::PyList;

        crate::Interpreter::without_stdlib(Default::default()).enter(|vm| {
            for tuple in [false, true] {
                for existing in [false, true] {
                    let elements = vec![vm.ctx.none(), vm.ctx.none()];
                    let allocation = elements.as_ptr();
                    let mut sequence: Box<dyn Traverse> = if tuple {
                        Box::new(PyTuple::new_unchecked(elements.into_boxed_slice()))
                    } else {
                        Box::new(PyList::from(elements))
                    };
                    let mut out = if existing {
                        vec![vm.ctx.new_int(1).into()]
                    } else {
                        Vec::new()
                    };
                    sequence.clear(&mut out);
                    if existing {
                        assert_eq!(out[0].try_to_value::<i32>(vm).unwrap(), 1);
                    } else {
                        assert_eq!(out.as_ptr(), allocation);
                    }
                    assert_eq!(out.len(), 2 + usize::from(existing));
                    assert!(out[usize::from(existing)..].iter().all(|x| vm.is_none(x)));
                    sequence.traverse(&mut |_| panic!("cleared sequence still owns an edge"));
                }
            }
        });
    }

    #[test]
    fn miri_test_type_initialization() {
        let hierarchy = init_type_hierarchy();

        assert!(hierarchy.type_type.class().is(&hierarchy.type_type));
        assert!(hierarchy.object_type.class().is(&hierarchy.type_type));
        assert!(hierarchy.tuple_type.class().is(&hierarchy.type_type));
        assert!(hierarchy.weakref_type.class().is(&hierarchy.type_type));

        let object_bases = hierarchy.object_type.bases.read();
        assert!(object_bases.as_slice().is_empty());
        assert!(object_bases.as_untyped().is(&hierarchy.empty_tuple));
        assert!(object_bases.as_untyped().class().is(&hierarchy.tuple_type));
        drop(object_bases);

        for typ in [
            &hierarchy.type_type,
            &hierarchy.tuple_type,
            &hierarchy.weakref_type,
        ] {
            let bases = typ.bases.read();
            assert_eq!(bases.as_slice().len(), 1);
            assert!(bases.as_slice()[0].is(&hierarchy.object_type));
            assert!(bases.as_untyped().class().is(&hierarchy.tuple_type));
        }
    }

    #[test]
    fn miri_test_drop() {
        //cspell:ignore dfghjkl
        let ctx = crate::Context::genesis();
        let obj = ctx.new_bytes(b"dfghjkl".to_vec());
        drop(obj);
    }

    #[test]
    fn weakref_allocation_defers_gc_tracking_until_publication() {
        crate::Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let target = vm.ctx.new_class(
                None,
                "WeakrefTarget",
                vm.ctx.types.object_type.to_owned(),
                Default::default(),
            );
            let subclass = vm.ctx.new_class(
                None,
                "WeakrefSubclass",
                vm.ctx.types.weakref_type.to_owned(),
                Default::default(),
            );
            for class in [
                vm.ctx.types.weakref_type.to_owned(),
                vm.ctx.types.weakproxy_type.to_owned(),
                vm.ctx.types.weakcallableproxy_type.to_owned(),
                subclass,
            ] {
                let dict = class
                    .slots
                    .flags
                    .has_feature(crate::types::PyTypeFlags::HAS_DICT)
                    .then(|| vm.ctx.new_dict());
                // Exercise the allocator boundary directly: an uninitialized
                // weakref must not be published through GC generation lists.
                // SAFETY: the class is PyWeak::class.
                let unpublished = unsafe {
                    PyRef::new_ref(
                        PyWeak {
                            pointers: Pointers::new(),
                            wr_object: Radium::new(ptr::null_mut()),
                            list: NonNull::dangling(),
                            weakrefs_lock: weakref_lock::select(target.as_object()
                                as *const PyObject
                                as usize),
                            callback: UnsafeCell::new(None),
                            hash: Radium::new(crate::common::hash::SENTINEL),
                        },
                        class.clone(),
                        dict,
                    )
                };
                assert_eq!(unpublished.as_object().0.gc_bits.load(Ordering::Relaxed), 0);
                assert!(!unpublished.as_object().is_gc_tracked());
                assert!(
                    !vm.state
                        .gc
                        .get_objects(None)
                        .iter()
                        .any(|object| object.is(unpublished.as_object()))
                );
                drop(unpublished);

                let published = target
                    .as_object()
                    .downgrade_with_typ(None, class, vm)
                    .unwrap();
                assert!(published.as_object().is_gc_tracked());
                assert!(
                    vm.state
                        .gc
                        .get_objects(None)
                        .iter()
                        .any(|object| object.is(published.as_object()))
                );
                assert_eq!(
                    published.wr_object.load(Ordering::Acquire),
                    target.as_object() as *const PyObject as *mut PyObject,
                );
            }
        });
    }

    /// A weakref node stays linked into its target's list until its own
    /// `Drop` unlinks it, and `WeakRefList::add` reads the class off every
    /// node it walks looking for a proxy to reuse. A node that lost its class
    /// while still linked made that walk dereference a null type pointer.
    #[cfg(feature = "threading")]
    #[test]
    fn weakref_proxies_keep_their_class_while_linked() {
        const THREADS: usize = 8;
        const ROUNDS: usize = 20_000;

        crate::Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let target: PyObjectRef = vm
                .ctx
                .new_class(
                    None,
                    "WeakrefTarget",
                    vm.ctx.types.object_type.to_owned(),
                    Default::default(),
                )
                .into();
            let workers = (0..THREADS)
                .map(|_| {
                    let thread_vm = vm.new_thread();
                    let target = target.clone();
                    std::thread::spawn(move || {
                        thread_vm.run(|vm| {
                            let proxy_type = vm.ctx.types.weakproxy_type.to_owned();
                            for _ in 0..ROUNDS {
                                let proxy = target
                                    .downgrade_with_typ(None, proxy_type.clone(), vm)
                                    .expect("a type object takes weakrefs");
                                drop(proxy);
                                vm.check_signals().unwrap();
                            }
                        })
                    })
                })
                .collect::<Vec<_>>();
            // Detach while joining: a thread that blocks attached never
            // reaches a safepoint, so a collection started by a worker could
            // not finish.
            vm.allow_threads(|| {
                for worker in workers {
                    worker.join().unwrap();
                }
            });
        });
    }
}
