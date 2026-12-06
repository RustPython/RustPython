/*
 * Builtin set type with a sequence of unique items.
 */
use super::{
    IterStatus, PositionIterInternal, PyAnyDict, PyBaseExceptionRef, PyDict, PyGenericAlias,
    PyTupleRef, PyType, PyTypeRef, builtins_iter, locked_step,
};
use crate::{
    AsObject, Context, Py, PyObject, PyObjectRef, PyPayload, PyRef, PyResult, TryFromObject,
    atomic_func,
    class::{PyClassDef, PyClassImpl, StaticType},
    common::{
        ascii,
        hash::PyHash,
        lock::{LazyLock, PyMutex},
        rc::PyRc,
        wtf8::Wtf8Buf,
    },
    convert::{ToPyResult, TransmuteFromObject},
    dict_inner::{self, DictSize},
    function::{
        ArgIterable, FuncArgs, NameOthers, OptionalArg, PosArgs, PyArithmeticValue,
        PyComparisonValue,
    },
    object::{Traverse, TraverseFn},
    protocol::{PyIterReturn, PyNumberMethods, PySequenceMethods},
    recursion::ReprGuard,
    types::AsNumber,
    types::{
        AsSequence, Comparable, Constructor, DefaultConstructor, Initializer, IterNext, Iterable,
        PyComparisonOp, SelfIter,
    },
    utils::collection_repr,
    vm::VirtualMachine,
};
use core::{borrow::Borrow, fmt};
use rustpython_common::{
    atomic::{Ordering, PyAtomic, Radium},
    hash,
};

pub(crate) type SetContentType = dict_inner::Dict<()>;

#[pyclass(module = false, name = "set", unhashable = true, traverse = "manual")]
#[derive(Default)]
pub struct PySet {
    pub(super) inner: PySetInner,
}

// SAFETY: the inner table visits each exclusively owned reference once.
unsafe impl Traverse for PySet {
    fn traverse(&self, tracer: &mut TraverseFn<'_>) {
        self.inner.traverse(tracer);
    }

    fn clear(&mut self, out: &mut Vec<PyObjectRef>) {
        Traverse::clear(&mut self.inner, out);
    }
}

impl PySet {
    /// Freeze a working set without hashing or comparing its keys again.
    pub(super) fn into_frozen(self) -> PyFrozenSet {
        PyFrozenSet {
            // Working set tables can have mutable aliases; copy the stored
            // entries so the result remains immutable after those aliases run.
            inner: self.inner.copy(),
            ..Default::default()
        }
    }

    #[deprecated(note = "Use `PySet::default().into_ref(ctx)` instead")]
    pub fn new_ref(ctx: &Context) -> PyRef<Self> {
        Self::default().into_ref(ctx)
    }

    pub(crate) fn marshal_len(&self) -> usize {
        self.inner.len()
    }

    #[must_use]
    pub fn next_entry(&self, position: usize) -> Option<(usize, PyObjectRef)> {
        self.inner
            .content
            .next_entry(position)
            .map(|(next, item, ())| (next, item))
    }

    #[must_use]
    pub fn elements(&self) -> Vec<PyObjectRef> {
        self.inner.elements()
    }

    pub(crate) fn try_elements(
        &self,
    ) -> Result<Vec<PyObjectRef>, alloc::collections::TryReserveError> {
        self.inner.content.try_keys()
    }

    fn union_multi(
        &self,
        others: impl core::iter::Iterator<Item = PyObjectRef>,
        vm: &VirtualMachine,
    ) -> PyResult<Self> {
        Ok(Self {
            inner: self.inner.union_multi(others, vm)?,
        })
    }
}

#[pyclass(
    module = false,
    name = "frozenset",
    unhashable = true,
    traverse = "manual"
)]
pub struct PyFrozenSet {
    inner: PySetInner,
    hash: PyAtomic<PyHash>,
}

// SAFETY: the inner table visits each exclusively owned reference once.
unsafe impl Traverse for PyFrozenSet {
    fn traverse(&self, tracer: &mut TraverseFn<'_>) {
        self.inner.traverse(tracer);
    }

    fn clear(&mut self, out: &mut Vec<PyObjectRef>) {
        Traverse::clear(&mut self.inner, out);
    }
}

impl Default for PyFrozenSet {
    fn default() -> Self {
        Self {
            inner: PySetInner::default(),
            hash: hash::SENTINEL.into(),
        }
    }
}

impl PyFrozenSet {
    // Also used by ssl.rs windows.
    pub fn from_iter(
        vm: &VirtualMachine,
        it: impl IntoIterator<Item = PyObjectRef>,
    ) -> PyResult<Self> {
        let inner = PySetInner::default();
        for elem in it {
            inner.add(&elem, vm)?;
        }
        // FIXME: empty set check
        Ok(Self {
            inner,
            ..Default::default()
        })
    }

    pub fn elements(&self) -> Vec<PyObjectRef> {
        self.inner.elements()
    }

    pub(crate) fn try_elements(
        &self,
    ) -> Result<Vec<PyObjectRef>, alloc::collections::TryReserveError> {
        self.inner.content.try_keys()
    }

    fn union_multi(
        &self,
        others: impl core::iter::Iterator<Item = PyObjectRef>,
        vm: &VirtualMachine,
    ) -> PyResult<Self> {
        Ok(Self {
            inner: self.inner.union_multi(others, vm)?,
            ..Default::default()
        })
    }
}

impl fmt::Debug for PySet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // TODO: implement more detailed, non-recursive Debug formatter
        f.write_str("set")
    }
}

impl fmt::Debug for PyFrozenSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // TODO: implement more detailed, non-recursive Debug formatter
        f.write_str("PyFrozenSet ")?;
        f.debug_set().entries(self.elements().iter()).finish()
    }
}

impl PyPayload for PySet {
    // Ordinary destruction can release the table directly after untracking.
    const CLEAR_ON_DEALLOC: bool = false;

    #[inline]
    fn class(ctx: &Context) -> &'static Py<PyType> {
        ctx.types.set_type
    }
}

impl PyPayload for PyFrozenSet {
    const CLEAR_ON_DEALLOC: bool = false;

    fn needs_gc(&self, class: &Py<PyType>) -> bool {
        // Subclasses can acquire instance state. Shared working tables may
        // still be mutated by another owner, so keep those tracked as well.
        if !class.is(Self::static_type()) || PyRc::strong_count(&self.inner.content) != 1 {
            return true;
        }
        self.inner.content.any_key(|key| {
            // Exact untracked frozensets are immutable and were checked at
            // allocation. Other untracked objects may later acquire GC edges.
            key.gc_may_have_edges()
                && !(key.class().is(Self::static_type()) && !key.is_gc_tracked())
        })
    }

    #[inline]
    fn class(ctx: &Context) -> &'static Py<PyType> {
        ctx.types.frozenset_type
    }
}

#[derive(Default, Clone)]
pub(super) struct PySetInner {
    content: PyRc<SetContentType>,
}

// SAFETY: a shared table owns only one reference per entry, regardless of its
// number of owners. Only attribute those edges to an exclusive owner; otherwise
// leave them as external roots rather than subtracting the same edges twice.
unsafe impl Traverse for PySetInner {
    fn traverse(&self, tracer: &mut TraverseFn<'_>) {
        if PyRc::strong_count(&self.content) == 1 {
            self.content.traverse(tracer);
        }
    }

    fn clear(&mut self, out: &mut Vec<PyObjectRef>) {
        if let Some(content) = PyRc::get_mut(&mut self.content) {
            // Detach before releasing keys: dropping them may re-enter Python.
            out.reserve(content.len());
            out.extend(content.drain_entries().map(|(key, ())| key));
        }
    }
}

impl PySetInner {
    /// Build a set from an arbitrary object, reusing stored hashes when the
    /// source is a set/frozenset/dict/frozendict.
    pub(super) fn from_object(iterable: PyObjectRef, vm: &VirtualMachine) -> PyResult<Self> {
        if let Some(source) = extract_set(&iterable) {
            // A fresh table can copy resident entries without comparing
            // colliding keys or invoking a subclass's iterator.
            return Ok(source.copy());
        }
        let set = Self::default();
        set.update_internal(iterable, vm)?;
        Ok(set)
    }

    /// Elements of `obj` with their stored hashes, or `None` if `obj` keeps
    /// none and must be iterated generically. Mirrors the `PyAnySet_Check` /
    /// `PyAnyDict_CheckExact` fast paths in CPython's `set_update_internal`.
    fn cached_hashes(obj: &PyObject, vm: &VirtualMachine) -> Option<Vec<(PyObjectRef, PyHash)>> {
        if let Some(set) = extract_set(obj) {
            Some(set.content.keys_with_hashes())
        } else {
            Self::exact_dict(obj, vm).map(|dict| dict._as_dict_inner().keys_with_hashes())
        }
    }

    fn exact_dict<'a>(obj: &'a PyObject, vm: &VirtualMachine) -> Option<&'a PyDict> {
        if obj.class().is(vm.ctx.types.dict_type) || obj.class().is(vm.ctx.types.frozendict_type) {
            PyAnyDict::from_object(obj).map(PyAnyDict::as_dict)
        } else {
            None
        }
    }

    fn union_multi(
        &self,
        others: impl core::iter::Iterator<Item = PyObjectRef>,
        vm: &VirtualMachine,
    ) -> PyResult<Self> {
        let res = self.copy();
        for other in others {
            if extract_set(&other).is_some_and(|other| PyRc::ptr_eq(&self.content, &other.content))
            {
                continue;
            }
            res.update_internal(other, vm)?;
        }
        Ok(res)
    }

    fn intersection_multi(
        &self,
        mut others: impl core::iter::Iterator<Item = PyObjectRef>,
        vm: &VirtualMachine,
    ) -> PyResult<Self> {
        let Some(other) = others.next() else {
            return Ok(self.copy());
        };
        let mut result = self.intersection(other, vm)?;
        for other in others {
            result = result.intersection(other, vm)?;
        }
        Ok(result)
    }

    fn difference_multi(
        &self,
        mut others: impl core::iter::Iterator<Item = PyObjectRef>,
        vm: &VirtualMachine,
    ) -> PyResult<Self> {
        let Some(other) = others.next() else {
            return Ok(self.copy());
        };
        let result = self.difference_new(other, vm)?;
        result.difference_update(others, vm)?;
        Ok(result)
    }

    fn len(&self) -> usize {
        self.content.len()
    }

    fn sizeof(&self) -> usize {
        self.content.sizeof()
    }

    fn copy(&self) -> Self {
        Self {
            content: PyRc::new((*self.content).clone()),
        }
    }

    fn contains(&self, needle: &PyObject, vm: &VirtualMachine) -> PyResult<bool> {
        let hash = needle.hash(vm).or_else(|exc| {
            Self::mutable_set_hash(needle, exc, vm).map_err(|exc| Self::hash_error(needle, exc, vm))
        })?;
        self.content.contains(vm, needle, hash)
    }

    /// Look up a key whose hash is already known, without a frozenset retry.
    pub(super) fn contains_known_hash(
        &self,
        needle: &PyObject,
        hash: PyHash,
        vm: &VirtualMachine,
    ) -> PyResult<bool> {
        self.content.contains(vm, needle, hash)
    }

    fn compare(&self, other: &Self, op: PyComparisonOp, vm: &VirtualMachine) -> PyResult<bool> {
        if op == PyComparisonOp::Ne {
            return self.compare(other, PyComparisonOp::Eq, vm).map(|eq| !eq);
        }
        if !op.eval_ord(self.len().cmp(&other.len())) {
            return Ok(false);
        }

        let (superset, subset) = match op {
            PyComparisonOp::Lt | PyComparisonOp::Le | PyComparisonOp::Eq => (other, self),
            _ => (self, other),
        };

        for (key, hash) in subset.content.keys_with_hashes() {
            if !superset.contains_known_hash(&key, hash, vm)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn union(&self, other: PyObjectRef, vm: &VirtualMachine) -> PyResult<Self> {
        self.update_internal(other, vm)?;
        Ok(self.clone())
    }

    pub(super) fn intersection(&self, other: PyObjectRef, vm: &VirtualMachine) -> PyResult<Self> {
        if let Some(other_set) = extract_set(other.as_object()) {
            return self.intersection_set(other_set, vm);
        }
        let set = Self::default();
        for item in other.get_iter(vm)?.into_iter::<PyObjectRef>(vm) {
            let obj = item?;
            let hash = obj.hash(vm)?;
            if self.contains_known_hash(&obj, hash, vm)? {
                set.add_known_hash(&obj, hash, vm)?;
                if set.len() >= self.len() {
                    break;
                }
            }
        }
        Ok(set)
    }

    fn intersection_set(&self, other: &Self, vm: &VirtualMachine) -> PyResult<Self> {
        if PyRc::ptr_eq(&self.content, &other.content) {
            return Ok(self.copy());
        }
        let (target, source) = if self.len() < other.len() {
            (other, self)
        } else {
            (self, other)
        };
        let set = Self::default();
        for (obj, hash) in source.content.keys_with_hashes() {
            if target.contains_known_hash(&obj, hash, vm)? {
                set.add_known_hash(&obj, hash, vm)?;
            }
        }
        Ok(set)
    }

    fn difference_new(&self, other: PyObjectRef, vm: &VirtualMachine) -> PyResult<Self> {
        // Scanning the left side avoids visiting and retaining a much larger
        // exclusion collection. Match CPython's comparison direction as well.
        if let Some(other_set) = extract_set(other.as_object()) {
            if self.len() >> 2 <= other_set.len() {
                return self
                    .difference_by(|key, hash| other_set.contains_known_hash(key, hash, vm), vm);
            }
        } else if let Some(dict) = Self::exact_dict(other.as_object(), vm)
            && self.len() >> 2 <= dict._as_dict_inner().len()
        {
            return self.difference_by(
                |key, hash| dict._as_dict_inner().contains(vm, key, hash),
                vm,
            );
        }
        self.copy().difference(other, vm)
    }

    // The dict-view caller supplies a private working table.
    pub(super) fn difference(&self, other: PyObjectRef, vm: &VirtualMachine) -> PyResult<Self> {
        self.difference_update(core::iter::once(other), vm)?;
        Ok(self.clone())
    }

    fn difference_by(
        &self,
        contains: impl Fn(&PyObject, PyHash) -> PyResult<bool>,
        vm: &VirtualMachine,
    ) -> PyResult<Self> {
        let result = Self::default();
        for (key, hash) in self.content.keys_with_hashes() {
            if !contains(&key, hash)? {
                result.add_known_hash(&key, hash, vm)?;
            }
        }
        Ok(result)
    }

    pub(super) fn symmetric_difference(
        &self,
        other: PyObjectRef,
        vm: &VirtualMachine,
    ) -> PyResult<Self> {
        // Build the right operand first, so its resident keys receive equality
        // comparisons and its iterator can mutate the left operand before use.
        let result = match extract_set(&other) {
            Some(other) => other.copy(),
            None => Self::from_object(other.clone(), vm)?,
        };
        result.toggle_entries(self.content.keys_with_hashes(), vm)?;
        Ok(result)
    }

    fn issuperset(&self, other: &PyObject, vm: &VirtualMachine) -> PyResult<bool> {
        if let Some(other_set) = extract_set(other) {
            return self.compare(other_set, PyComparisonOp::Ge, vm);
        }
        for item in other.get_iter(vm)?.into_iter::<PyObjectRef>(vm) {
            let item = item?;
            let hash = Self::key_hash(&item, vm)?;
            if !self.contains_known_hash(&item, hash, vm)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn issubset(&self, other: &PyObject, vm: &VirtualMachine) -> PyResult<bool> {
        if let Some(other_set) = extract_set(other) {
            return self.compare(other_set, PyComparisonOp::Le, vm);
        }
        // The binding owns the source until after the size comparison. Its
        // finalizer must not mutate self between intersection and comparison.
        Ok(self.intersection(other.to_owned(), vm)?.len() == self.len())
    }

    pub(super) fn isdisjoint(&self, other: &PyObject, vm: &VirtualMachine) -> PyResult<bool> {
        if let Some(other_set) = extract_set(other) {
            if core::ptr::eq(self, other_set) {
                return Ok(self.len() == 0);
            }
            let other_type = other.class();
            if other_type.is(vm.ctx.types.set_type) || other_type.is(vm.ctx.types.frozenset_type) {
                let (target, source) = if self.len() < other_set.len() {
                    (other_set, self)
                } else {
                    (self, other_set)
                };
                for (key, hash) in source.content.keys_with_hashes() {
                    if target.contains_known_hash(&key, hash, vm)? {
                        return Ok(false);
                    }
                }
                return Ok(true);
            }
        }
        for item in other.get_iter(vm)?.into_iter::<PyObjectRef>(vm) {
            let item = item?;
            let hash = Self::key_hash(&item, vm)?;
            if self.contains_known_hash(&item, hash, vm)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn repr(&self, class_name: Option<&str>, vm: &VirtualMachine) -> PyResult<Wtf8Buf> {
        let empty = format!("{}()", class_name.unwrap_or("set"));
        collection_repr(
            class_name,
            "{",
            "}",
            &empty,
            self.elements().iter().map(|o| &**o),
            vm,
        )
    }

    fn add(&self, item: &PyObject, vm: &VirtualMachine) -> PyResult<()> {
        let hash = Self::key_hash(item, vm)?;
        self.add_known_hash(item, hash, vm)
    }

    /// [`Self::add`] with a known hash.
    fn add_known_hash(&self, item: &PyObject, hash: PyHash, vm: &VirtualMachine) -> PyResult<()> {
        self.insert_known_hash(item, hash, vm)
    }

    /// Insert a key without translating exceptions from its equality callback.
    pub(super) fn insert_known_hash(
        &self,
        item: &PyObject,
        hash: PyHash,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        self.content.insert(vm, item, hash, ())
    }

    fn remove(&self, item: &PyObject, vm: &VirtualMachine) -> PyResult<()> {
        if self.discard(item, vm)? {
            Ok(())
        } else {
            Err(vm.new_key_error(item.to_owned()))
        }
    }

    fn discard(&self, item: &PyObject, vm: &VirtualMachine) -> PyResult<bool> {
        self.discard_key(item, vm).or_else(|exc| {
            let hash = Self::mutable_set_hash(item, exc, vm)?;
            self.content.delete_if_exists(vm, item, hash)
        })
    }

    fn discard_key(&self, item: &PyObject, vm: &VirtualMachine) -> PyResult<bool> {
        let hash = Self::key_hash(item, vm)?;
        self.content.delete_if_exists(vm, item, hash)
    }

    fn clear(&self) {
        self.content.clear()
    }

    fn elements(&self) -> Vec<PyObjectRef> {
        self.content.keys()
    }

    fn pop(&self, vm: &VirtualMachine) -> PyResult {
        // TODO: should be pop_front, but that requires rearranging every index
        if let Some((key, _)) = self.content.pop_back() {
            Ok(key)
        } else {
            let err_msg = vm.ctx.new_str(ascii!("pop from an empty set")).into();
            Err(vm.new_key_error(err_msg))
        }
    }

    fn update_internal(&self, iterable: PyObjectRef, vm: &VirtualMachine) -> PyResult<()> {
        // check set or frozenset
        if let Ok(any_set) = PyRef::<PyAnySet>::try_from_object(vm, iterable.to_owned()) {
            self.merge_set(any_set, vm)
        } else if let Some(dict) = Self::exact_dict(&iterable, vm) {
            self.merge_dict(dict, vm)
        } else {
            for item in iterable.get_iter(vm)?.into_iter::<PyObjectRef>(vm) {
                let item = item?;
                self.add(&item, vm)?;
            }
            Ok(())
        }
    }

    fn merge_set(&self, any_set: PyRef<PyAnySet>, vm: &VirtualMachine) -> PyResult<()> {
        if PyRc::ptr_eq(&self.content, &any_set.as_inner().content) {
            return Ok(());
        }
        for (item, hash) in any_set.as_inner().content.keys_with_hashes() {
            self.add_known_hash(&item, hash, vm)?;
        }
        Ok(())
    }

    fn merge_dict(&self, dict: &PyDict, vm: &VirtualMachine) -> PyResult<()> {
        // Equality between colliding keys can change the source dictionary.
        // Match the live _PyDict_Next traversal used by set_update_dict.
        let mut position = 0;
        while let Some((next_position, key, value, hash)) =
            dict._as_dict_inner().next_entry_with_hash(position)
        {
            position = next_position;
            drop(value);
            self.add_known_hash(&key, hash, vm)?;
        }
        Ok(())
    }

    fn intersection_update(
        &self,
        others: impl core::iter::Iterator<Item = PyObjectRef>,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        let temp_inner = self.intersection_multi(others, vm)?;
        let content = PyRc::try_unwrap(temp_inner.content).unwrap_or_else(|table| (*table).clone());
        self.content.replace_contents(content);
        Ok(())
    }

    fn difference_update(
        &self,
        others: impl core::iter::Iterator<Item = PyObjectRef>,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        for iterable in others {
            let elements = if let Some(other_set) = extract_set(iterable.as_object()) {
                if PyRc::ptr_eq(&self.content, &other_set.content) {
                    self.clear();
                    continue;
                }
                // Build the intersection first: besides bounding the work by
                // our size, this preserves CPython's equality/error ordering.
                Some(if other_set.len() >> 3 > self.len() {
                    self.intersection_set(other_set, vm)?
                        .content
                        .keys_with_hashes()
                } else {
                    other_set.content.keys_with_hashes()
                })
            } else {
                None
            };
            if let Some(elements) = elements {
                for (item, hash) in elements {
                    self.content.delete_if_exists(vm, &*item, hash)?;
                }
                continue;
            }
            for item in iterable.get_iter(vm)?.into_iter::<PyObjectRef>(vm) {
                let item = item?;
                self.discard_key(&item, vm)?;
            }
        }
        Ok(())
    }

    pub(super) fn symmetric_difference_update(
        &self,
        others: impl core::iter::Iterator<Item = PyObjectRef>,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        for iterable in others {
            if extract_set(&iterable)
                .is_some_and(|other| PyRc::ptr_eq(&self.content, &other.content))
            {
                self.clear();
                continue;
            }
            let iterable_set;
            let elements = if let Some(elements) = Self::cached_hashes(iterable.as_object(), vm) {
                // the source is already duplicate-free
                elements
            } else {
                // We want to remove duplicates in iterable
                // Keep the source alive through toggle_entries: its finalizer may mutate the set.
                #[allow(clippy::redundant_clone)]
                {
                    iterable_set = Self::from_object(iterable.clone(), vm)?;
                }
                iterable_set.content.keys_with_hashes()
            };
            self.toggle_entries(elements, vm)?;
        }
        Ok(())
    }

    fn toggle_entries(
        &self,
        elements: Vec<(PyObjectRef, PyHash)>,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        for (item, hash) in elements {
            self.content.delete_or_insert(vm, &item, hash, ())?;
        }
        Ok(())
    }

    fn hash(&self) -> PyHash {
        let hasher =
            self.content
                .fold_hashes(hash::FrozenSetHash::new, |mut hasher, element_hash| {
                    hasher.add(element_hash);
                    hasher
                });
        hasher.finish()
    }

    // Mutable-set lookup borrows the frozenset hash algorithm, not a converted
    // key: comparisons must still receive the caller's original object.
    fn mutable_set_hash(
        item: &PyObject,
        exc: PyBaseExceptionRef,
        vm: &VirtualMachine,
    ) -> PyResult<PyHash> {
        if exc.fast_isinstance(vm.ctx.exceptions.type_error)
            && let Some(set) = item.downcast_ref::<PySet>()
        {
            // Clearing the swallowed exception can mutate the lookup key.
            drop(exc);
            Ok(set.inner.hash())
        } else {
            Err(exc)
        }
    }

    fn key_hash(item: &PyObject, vm: &VirtualMachine) -> PyResult<PyHash> {
        item.hash(vm).map_err(|exc| Self::hash_error(item, exc, vm))
    }

    fn hash_error(
        item: &PyObject,
        exc: PyBaseExceptionRef,
        vm: &VirtualMachine,
    ) -> PyBaseExceptionRef {
        super::dict::contextualize_hash_error(item, "set", "element", exc, vm)
    }
}

fn extract_set(obj: &PyObject) -> Option<&PySetInner> {
    match_class!(match obj {
        ref set @ PySet => Some(&set.inner),
        ref frozen @ PyFrozenSet => Some(&frozen.inner),
        _ => None,
    })
}

/// Elements of `obj` with their stored hashes, or `None` unless `obj` is exactly
/// a `set` or `frozenset` — `PyAnySet_CheckExact`, where [`extract_set`] is the
/// subclass-inclusive `PyAnySet_Check`.
pub(super) fn exact_set_keys_with_hashes(
    obj: &PyObject,
    vm: &VirtualMachine,
) -> Option<Vec<(PyObjectRef, PyHash)>> {
    let inner = obj
        .downcast_ref_if_exact::<PySet>(vm)
        .map(|set| &set.inner)
        .or_else(|| {
            obj.downcast_ref_if_exact::<PyFrozenSet>(vm)
                .map(|frozen| &frozen.inner)
        })?;
    Some(inner.content.keys_with_hashes())
}

fn reduce_set(
    zelf: &PyObject,
    vm: &VirtualMachine,
) -> PyResult<(PyTypeRef, PyTupleRef, PyObjectRef)> {
    let keys = vm.ctx.new_list(vm.extract_elements_sized(zelf, &|| 0, Ok)?);
    let args = vm.new_tuple((keys,));
    let state = zelf
        .get_attr(identifier!(vm, __getstate__), vm)?
        .call((), vm)?;
    Ok((zelf.class().to_owned(), args, state))
}

impl PySet {
    fn __len__(&self) -> usize {
        self.inner.len()
    }

    pub fn contains(&self, needle: &PyObject, vm: &VirtualMachine) -> PyResult<bool> {
        self.inner.contains(needle, vm)
    }

    fn __or__(&self, other: PyObjectRef, vm: &VirtualMachine) -> PyResult<PyArithmeticValue<Self>> {
        if let Ok(other) = PyRef::<PyAnySet>::try_from_object(vm, other) {
            Ok(PyArithmeticValue::Implemented(
                self.union_multi(core::iter::once(other.into_object()), vm)?,
            ))
        } else {
            Ok(PyArithmeticValue::NotImplemented)
        }
    }

    fn __and__(
        &self,
        other: PyObjectRef,
        vm: &VirtualMachine,
    ) -> PyResult<PyArithmeticValue<Self>> {
        if let Ok(other) = PyRef::<PyAnySet>::try_from_object(vm, other) {
            Ok(PyArithmeticValue::Implemented(Self {
                inner: self.inner.intersection(other.into_object(), vm)?,
            }))
        } else {
            Ok(PyArithmeticValue::NotImplemented)
        }
    }

    fn __sub__(
        &self,
        other: PyObjectRef,
        vm: &VirtualMachine,
    ) -> PyResult<PyArithmeticValue<Self>> {
        if let Ok(other) = PyRef::<PyAnySet>::try_from_object(vm, other) {
            Ok(PyArithmeticValue::Implemented(Self {
                inner: self.inner.difference_new(other.into_object(), vm)?,
            }))
        } else {
            Ok(PyArithmeticValue::NotImplemented)
        }
    }

    fn __rsub__(
        zelf: PyRef<Self>,
        other: PyObjectRef,
        vm: &VirtualMachine,
    ) -> PyResult<PyArithmeticValue<Self>> {
        if let Ok(other) = PyRef::<PyAnySet>::try_from_object(vm, other) {
            Ok(PyArithmeticValue::Implemented(Self {
                inner: other.as_inner().difference_new(zelf.into(), vm)?,
            }))
        } else {
            Ok(PyArithmeticValue::NotImplemented)
        }
    }

    fn __xor__(
        &self,
        other: PyObjectRef,
        vm: &VirtualMachine,
    ) -> PyResult<PyArithmeticValue<Self>> {
        if let Ok(other) = PyRef::<PyAnySet>::try_from_object(vm, other) {
            Ok(PyArithmeticValue::Implemented(Self {
                inner: self.inner.symmetric_difference(other.into_object(), vm)?,
            }))
        } else {
            Ok(PyArithmeticValue::NotImplemented)
        }
    }

    fn __ior__(
        zelf: PyRef<Self>,
        set: PyRef<PyAnySet>,
        vm: &VirtualMachine,
    ) -> PyResult<PyRef<Self>> {
        zelf.inner.merge_set(set, vm)?;
        Ok(zelf)
    }

    fn __iand__(
        zelf: PyRef<Self>,
        set: PyRef<PyAnySet>,
        vm: &VirtualMachine,
    ) -> PyResult<PyRef<Self>> {
        if !set.is(zelf.as_object()) {
            zelf.inner
                .intersection_update(core::iter::once(set.into_object()), vm)?;
        }
        Ok(zelf)
    }

    fn __isub__(
        zelf: PyRef<Self>,
        set: PyRef<PyAnySet>,
        vm: &VirtualMachine,
    ) -> PyResult<PyRef<Self>> {
        if set.is(zelf.as_object()) {
            zelf.inner.clear();
        } else {
            zelf.inner
                .difference_update(core::iter::once(set.into_object()), vm)?;
        }
        Ok(zelf)
    }

    fn __ixor__(
        zelf: PyRef<Self>,
        set: PyRef<PyAnySet>,
        vm: &VirtualMachine,
    ) -> PyResult<PyRef<Self>> {
        if set.is(zelf.as_object()) {
            zelf.inner.clear();
        } else {
            zelf.inner
                .symmetric_difference_update(core::iter::once(set.into_object()), vm)?;
        }
        Ok(zelf)
    }

    pub fn add(&self, object: PyObjectRef, vm: &VirtualMachine) -> PyResult<()> {
        self.inner.add(&object, vm)
    }
}

#[pyclass(
    with(Constructor, Initializer, AsSequence, Comparable, Iterable, AsNumber),
    flags(BASETYPE, _MATCH_SELF, HAS_WEAKREF)
)]
impl Py<PySet> {
    #[pymethod]
    #[inline]
    fn __repr__(
        zelf: &::rustpython_vm::PyObject,
        vm: &::rustpython_vm::VirtualMachine,
    ) -> ::rustpython_vm::PyResult<::rustpython_vm::builtins::PyStrRef> {
        let zelf = zelf
            .downcast_ref::<PySet>()
            .ok_or_else(|| vm.new_type_error("unexpected payload for __repr__"))?;
        Ok(vm.ctx.new_str(PySet::repr_wtf8(zelf, vm)?))
    }

    #[pymethod(coexist)]
    fn __contains__(&self, object: PyObjectRef, vm: &VirtualMachine) -> PyResult<bool> {
        self.contains(&object, vm)
    }

    #[pymethod]
    fn __sizeof__(&self) -> usize {
        core::mem::size_of::<PySet>() + self.inner.sizeof()
    }

    #[pymethod]
    fn copy(&self) -> PySet {
        PySet {
            inner: self.inner.copy(),
        }
    }

    #[pymethod]
    fn union(
        &self,
        others: PosArgs<PyObjectRef, NameOthers>,
        vm: &VirtualMachine,
    ) -> PyResult<PySet> {
        self.union_multi(others.into_iter(), vm)
    }

    #[pymethod]
    fn intersection(
        &self,
        others: PosArgs<PyObjectRef, NameOthers>,
        vm: &VirtualMachine,
    ) -> PyResult<PySet> {
        Ok(PySet {
            inner: self.inner.intersection_multi(others.into_iter(), vm)?,
        })
    }

    #[pymethod]
    fn difference(
        &self,
        others: PosArgs<PyObjectRef, NameOthers>,
        vm: &VirtualMachine,
    ) -> PyResult<PySet> {
        Ok(PySet {
            inner: self.inner.difference_multi(others.into_iter(), vm)?,
        })
    }

    #[pymethod]
    fn symmetric_difference(&self, other: PyObjectRef, vm: &VirtualMachine) -> PyResult<PySet> {
        Ok(PySet {
            inner: self.inner.symmetric_difference(other, vm)?,
        })
    }

    #[pymethod]
    fn issubset(&self, other: ArgIterable, vm: &VirtualMachine) -> PyResult<bool> {
        self.inner.issubset(other.as_object(), vm)
    }

    #[pymethod]
    fn issuperset(&self, other: ArgIterable, vm: &VirtualMachine) -> PyResult<bool> {
        self.inner.issuperset(other.as_object(), vm)
    }

    #[pymethod]
    fn isdisjoint(&self, other: ArgIterable, vm: &VirtualMachine) -> PyResult<bool> {
        self.inner.isdisjoint(other.as_object(), vm)
    }

    #[pymethod]
    pub fn add(&self, object: PyObjectRef, vm: &VirtualMachine) -> PyResult<()> {
        self.payload.add(object, vm)
    }

    #[pymethod]
    fn remove(&self, object: PyObjectRef, vm: &VirtualMachine) -> PyResult<()> {
        self.inner.remove(&object, vm)
    }

    #[pymethod]
    pub fn discard(&self, object: PyObjectRef, vm: &VirtualMachine) -> PyResult<()> {
        self.inner.discard(&object, vm).map(|_| ())
    }

    #[pymethod]
    pub fn clear(&self) {
        self.inner.clear()
    }

    #[pymethod]
    pub fn pop(&self, vm: &VirtualMachine) -> PyResult {
        self.inner.pop(vm)
    }

    #[pymethod]
    fn update(
        &self,
        others: PosArgs<PyObjectRef, NameOthers>,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        for iterable in others {
            self.inner.update_internal(iterable, vm)?;
        }
        Ok(())
    }

    #[pymethod]
    fn intersection_update(
        &self,
        others: PosArgs<PyObjectRef, NameOthers>,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        self.inner.intersection_update(others.into_iter(), vm)?;
        Ok(())
    }

    #[pymethod]
    fn difference_update(
        &self,
        others: PosArgs<PyObjectRef, NameOthers>,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        self.inner.difference_update(others.into_iter(), vm)
    }

    #[pymethod]
    fn symmetric_difference_update(&self, other: PyObjectRef, vm: &VirtualMachine) -> PyResult<()> {
        self.inner
            .symmetric_difference_update(core::iter::once(other), vm)
    }

    #[pymethod]
    fn __reduce__(
        zelf: PyRef<PySet>,
        vm: &VirtualMachine,
    ) -> PyResult<(PyTypeRef, PyTupleRef, PyObjectRef)> {
        reduce_set(zelf.as_ref(), vm)
    }

    #[pyclassmethod]
    fn __class_getitem__(
        cls: PyTypeRef,
        object: PyObjectRef,
        vm: &VirtualMachine,
    ) -> PyResult<PyGenericAlias> {
        PyGenericAlias::from_args(cls, object, vm)
    }
}

impl DefaultConstructor for PySet {}

impl Initializer for PySet {
    type Args = crate::function::PositionalIterable;

    fn init(zelf: &Py<Self>, args: Self::Args, vm: &VirtualMachine) -> PyResult<()> {
        zelf.clear();
        if let OptionalArg::Present(it) = args.iterable {
            zelf.update(PosArgs::<PyObjectRef, NameOthers>::named(vec![it]), vm)?;
        }
        Ok(())
    }
}

impl AsSequence for PySet {
    fn as_sequence() -> &'static PySequenceMethods {
        static AS_SEQUENCE: LazyLock<PySequenceMethods> = LazyLock::new(|| PySequenceMethods {
            length: atomic_func!(|seq, _vm| Ok(PySet::sequence_downcast(seq).__len__())),
            contains: atomic_func!(
                |seq, needle, vm| PySet::sequence_downcast(seq).contains(needle, vm)
            ),
            ..PySequenceMethods::NOT_IMPLEMENTED
        });
        &AS_SEQUENCE
    }
}

impl Comparable for PySet {
    fn cmp(
        zelf: &crate::Py<Self>,
        other: &PyObject,
        op: PyComparisonOp,
        vm: &VirtualMachine,
    ) -> PyResult<PyComparisonValue> {
        extract_set(other).map_or(Ok(PyComparisonValue::NotImplemented), |other| {
            Ok(zelf.inner.compare(other, op, vm)?.into())
        })
    }
}

impl Iterable for PySet {
    fn iter(zelf: PyRef<Self>, vm: &VirtualMachine) -> PyResult {
        Ok(PySetIterator::new(zelf.into()).into_pyobject(vm))
    }
}

impl AsNumber for PySet {
    fn as_number() -> &'static PyNumberMethods {
        static AS_NUMBER: PyNumberMethods = PyNumberMethods {
            // Binary ops check both operands are sets (like CPython's set_sub, etc.)
            // This is needed because __rsub__ swaps operands: a.__rsub__(b) calls subtract(b, a)
            subtract: Some(|a, b, vm| {
                if !PyRef::<PyAnySet>::check(a, vm) || !PyRef::<PyAnySet>::check(b, vm) {
                    return Ok(vm.ctx.not_implemented());
                }
                if let Some(a) = a.downcast_ref::<PySet>() {
                    a.__sub__(b.to_owned(), vm).to_pyresult(vm)
                } else if let Some(a) = a.downcast_ref::<PyFrozenSet>() {
                    // When called via __rsub__, a might be PyFrozenSet
                    a.__sub__(b.to_owned(), vm)
                        .map(|r| r.map(|s| PySet { inner: s.inner }))
                        .to_pyresult(vm)
                } else {
                    Ok(vm.ctx.not_implemented())
                }
            }),
            and: Some(|a, b, vm| {
                if !PyRef::<PyAnySet>::check(a, vm) || !PyRef::<PyAnySet>::check(b, vm) {
                    return Ok(vm.ctx.not_implemented());
                }
                if let Some(a) = a.downcast_ref::<PySet>() {
                    a.__and__(b.to_owned(), vm).to_pyresult(vm)
                } else if let Some(a) = a.downcast_ref::<PyFrozenSet>() {
                    a.__and__(b.to_owned(), vm)
                        .map(|r| r.map(|s| PySet { inner: s.inner }))
                        .to_pyresult(vm)
                } else {
                    Ok(vm.ctx.not_implemented())
                }
            }),
            xor: Some(|a, b, vm| {
                if !PyRef::<PyAnySet>::check(a, vm) || !PyRef::<PyAnySet>::check(b, vm) {
                    return Ok(vm.ctx.not_implemented());
                }
                if let Some(a) = a.downcast_ref::<PySet>() {
                    a.__xor__(b.to_owned(), vm).to_pyresult(vm)
                } else if let Some(a) = a.downcast_ref::<PyFrozenSet>() {
                    a.__xor__(b.to_owned(), vm)
                        .map(|r| r.map(|s| PySet { inner: s.inner }))
                        .to_pyresult(vm)
                } else {
                    Ok(vm.ctx.not_implemented())
                }
            }),
            or: Some(|a, b, vm| {
                if !PyRef::<PyAnySet>::check(a, vm) || !PyRef::<PyAnySet>::check(b, vm) {
                    return Ok(vm.ctx.not_implemented());
                }
                if let Some(a) = a.downcast_ref::<PySet>() {
                    a.__or__(b.to_owned(), vm).to_pyresult(vm)
                } else if let Some(a) = a.downcast_ref::<PyFrozenSet>() {
                    a.__or__(b.to_owned(), vm)
                        .map(|r| r.map(|s| PySet { inner: s.inner }))
                        .to_pyresult(vm)
                } else {
                    Ok(vm.ctx.not_implemented())
                }
            }),
            inplace_subtract: Some(|a, b, vm| {
                if let Some(a) = a.downcast_ref::<PySet>()
                    && PyRef::<PyAnySet>::check(b, vm)
                {
                    PySet::__isub__(
                        a.to_owned(),
                        PyRef::<PyAnySet>::try_from_object(vm, b.to_owned())?,
                        vm,
                    )
                    .to_pyresult(vm)
                } else {
                    Ok(vm.ctx.not_implemented())
                }
            }),
            inplace_and: Some(|a, b, vm| {
                if let Some(a) = a.downcast_ref::<PySet>()
                    && PyRef::<PyAnySet>::check(b, vm)
                {
                    PySet::__iand__(
                        a.to_owned(),
                        PyRef::<PyAnySet>::try_from_object(vm, b.to_owned())?,
                        vm,
                    )
                    .to_pyresult(vm)
                } else {
                    Ok(vm.ctx.not_implemented())
                }
            }),
            inplace_xor: Some(|a, b, vm| {
                if let Some(a) = a.downcast_ref::<PySet>()
                    && PyRef::<PyAnySet>::check(b, vm)
                {
                    PySet::__ixor__(
                        a.to_owned(),
                        PyRef::<PyAnySet>::try_from_object(vm, b.to_owned())?,
                        vm,
                    )
                    .to_pyresult(vm)
                } else {
                    Ok(vm.ctx.not_implemented())
                }
            }),
            inplace_or: Some(|a, b, vm| {
                if let Some(a) = a.downcast_ref::<PySet>()
                    && PyRef::<PyAnySet>::check(b, vm)
                {
                    PySet::__ior__(
                        a.to_owned(),
                        PyRef::<PyAnySet>::try_from_object(vm, b.to_owned())?,
                        vm,
                    )
                    .to_pyresult(vm)
                } else {
                    Ok(vm.ctx.not_implemented())
                }
            }),
            ..PyNumberMethods::NOT_IMPLEMENTED
        };
        &AS_NUMBER
    }
}

impl PySet {
    #[inline]
    fn repr_wtf8(zelf: &crate::Py<Self>, vm: &VirtualMachine) -> PyResult<Wtf8Buf> {
        let class = zelf.class();
        let borrowed_name = class.name();
        let class_name = &*borrowed_name;

        if zelf.inner.len() == 0 {
            return Ok(Wtf8Buf::from(format!("{class_name}()")));
        }

        if let Some(_guard) = ReprGuard::enter(vm, zelf.as_object()) {
            let name = (!class.is(vm.ctx.types.set_type)).then_some(class_name);
            zelf.inner.repr(name, vm)
        } else {
            Ok(Wtf8Buf::from(format!("{class_name}(...)")))
        }
    }
}

impl Constructor for PyFrozenSet {
    type Args = crate::function::PositionalIterable;

    fn slot_new(cls: PyTypeRef, args: FuncArgs, vm: &VirtualMachine) -> PyResult {
        let is_exact_frozenset = cls.is(vm.ctx.types.frozenset_type);
        let is_frozenset_init = {
            let cls_init = cls
                .slots
                .init
                .load()
                .map(|init| crate::types::fn_addr(init));
            let frozenset_init = vm
                .ctx
                .types
                .frozenset_type
                .slots
                .init
                .load()
                .map(|init| crate::types::fn_addr(init));
            cls_init == frozenset_init
        };

        // Optimizations for exact frozenset type
        let iterable_opt = if is_exact_frozenset || is_frozenset_init {
            let iterable: crate::function::PositionalIterable = args.bind_for(vm, Self::NAME)?;
            let iterable = iterable.iterable;

            // Return exact frozenset as-is
            if is_exact_frozenset
                && let OptionalArg::Present(input) = &iterable
                && input.class().is(vm.ctx.types.frozenset_type)
            {
                return Ok(input.clone());
            }

            iterable
        } else {
            match &args.args[..] {
                [] => OptionalArg::Missing,
                [iterable] => OptionalArg::Present(iterable.clone()),
                slice => {
                    return Err(vm.new_arity_type_error(Self::NAME, 0..=1, slice.len()));
                }
            }
        };

        let payload = Self::py_new(
            &cls,
            Self::Args {
                iterable: iterable_opt,
            },
            vm,
        )?;

        // Return empty frozenset singleton
        if is_exact_frozenset && payload.inner.len() == 0 {
            return Ok(vm.ctx.empty_frozenset.clone().into());
        }

        payload.into_ref_with_type(vm, cls).map(Into::into)
    }

    fn py_new(_cls: &Py<PyType>, args: Self::Args, vm: &VirtualMachine) -> PyResult<Self> {
        let inner = match args.iterable {
            OptionalArg::Present(iterable) => PySetInner::from_object(iterable, vm)?,
            OptionalArg::Missing => PySetInner::default(),
        };
        Ok(Self {
            inner,
            ..Default::default()
        })
    }
}

impl PyFrozenSet {
    fn __len__(&self) -> usize {
        self.inner.len()
    }

    pub fn contains(&self, needle: &PyObject, vm: &VirtualMachine) -> PyResult<bool> {
        self.inner.contains(needle, vm)
    }

    fn __or__(&self, other: PyObjectRef, vm: &VirtualMachine) -> PyResult<PyArithmeticValue<Self>> {
        if let Ok(set) = PyRef::<PyAnySet>::try_from_object(vm, other) {
            Ok(PyArithmeticValue::Implemented(
                self.union_multi(core::iter::once(set.into_object()), vm)?,
            ))
        } else {
            Ok(PyArithmeticValue::NotImplemented)
        }
    }

    fn __and__(
        &self,
        other: PyObjectRef,
        vm: &VirtualMachine,
    ) -> PyResult<PyArithmeticValue<Self>> {
        if let Ok(other) = PyRef::<PyAnySet>::try_from_object(vm, other) {
            Ok(PyArithmeticValue::Implemented(Self {
                inner: self.inner.intersection(other.into_object(), vm)?,
                ..Default::default()
            }))
        } else {
            Ok(PyArithmeticValue::NotImplemented)
        }
    }

    fn __sub__(
        &self,
        other: PyObjectRef,
        vm: &VirtualMachine,
    ) -> PyResult<PyArithmeticValue<Self>> {
        if let Ok(other) = PyRef::<PyAnySet>::try_from_object(vm, other) {
            Ok(PyArithmeticValue::Implemented(Self {
                inner: self.inner.difference_new(other.into_object(), vm)?,
                ..Default::default()
            }))
        } else {
            Ok(PyArithmeticValue::NotImplemented)
        }
    }

    fn __rsub__(
        zelf: PyRef<Self>,
        other: PyObjectRef,
        vm: &VirtualMachine,
    ) -> PyResult<PyArithmeticValue<Self>> {
        if let Ok(other) = PyRef::<PyAnySet>::try_from_object(vm, other) {
            Ok(PyArithmeticValue::Implemented(Self {
                inner: other.as_inner().difference_new(zelf.into(), vm)?,
                ..Default::default()
            }))
        } else {
            Ok(PyArithmeticValue::NotImplemented)
        }
    }

    fn __xor__(
        &self,
        other: PyObjectRef,
        vm: &VirtualMachine,
    ) -> PyResult<PyArithmeticValue<Self>> {
        if let Ok(other) = PyRef::<PyAnySet>::try_from_object(vm, other) {
            Ok(PyArithmeticValue::Implemented(Self {
                inner: self.inner.symmetric_difference(other.into_object(), vm)?,
                ..Default::default()
            }))
        } else {
            Ok(PyArithmeticValue::NotImplemented)
        }
    }
}

#[pyclass(
    flags(BASETYPE, _MATCH_SELF, HAS_WEAKREF),
    with(Constructor, AsSequence, Comparable, Iterable, AsNumber)
)]
impl Py<PyFrozenSet> {
    #[pymethod]
    #[inline]
    fn __hash__(
        zelf: &::rustpython_vm::PyObject,
        vm: &::rustpython_vm::VirtualMachine,
    ) -> PyResult<PyHash> {
        let zelf = zelf
            .downcast_ref::<PyFrozenSet>()
            .ok_or_else(|| vm.new_type_error("unexpected payload for __hash__"))?;
        Ok(PyFrozenSet::hash_value(zelf))
    }

    #[pymethod]
    #[inline]
    fn __repr__(
        zelf: &::rustpython_vm::PyObject,
        vm: &::rustpython_vm::VirtualMachine,
    ) -> ::rustpython_vm::PyResult<::rustpython_vm::builtins::PyStrRef> {
        let zelf = zelf
            .downcast_ref::<PyFrozenSet>()
            .ok_or_else(|| vm.new_type_error("unexpected payload for __repr__"))?;
        Ok(vm.ctx.new_str(PyFrozenSet::repr_wtf8(zelf, vm)?))
    }

    #[pymethod(coexist)]
    fn __contains__(&self, object: PyObjectRef, vm: &VirtualMachine) -> PyResult<bool> {
        self.contains(&object, vm)
    }

    #[pymethod]
    fn __sizeof__(&self) -> usize {
        core::mem::size_of::<PyFrozenSet>() + self.inner.sizeof()
    }

    #[pymethod]
    fn copy(zelf: PyRef<PyFrozenSet>, vm: &VirtualMachine) -> PyRef<PyFrozenSet> {
        if zelf.class().is(vm.ctx.types.frozenset_type) {
            zelf
        } else {
            PyFrozenSet {
                inner: zelf.inner.copy(),
                ..Default::default()
            }
            .into_ref(&vm.ctx)
        }
    }

    #[pymethod]
    fn union(
        &self,
        others: PosArgs<PyObjectRef, NameOthers>,
        vm: &VirtualMachine,
    ) -> PyResult<PyFrozenSet> {
        self.union_multi(others.into_iter(), vm)
    }

    #[pymethod]
    fn intersection(
        &self,
        others: PosArgs<PyObjectRef, NameOthers>,
        vm: &VirtualMachine,
    ) -> PyResult<PyFrozenSet> {
        Ok(PyFrozenSet {
            inner: self.inner.intersection_multi(others.into_iter(), vm)?,
            ..Default::default()
        })
    }

    #[pymethod]
    fn difference(
        &self,
        others: PosArgs<PyObjectRef, NameOthers>,
        vm: &VirtualMachine,
    ) -> PyResult<PyFrozenSet> {
        Ok(PyFrozenSet {
            inner: self.inner.difference_multi(others.into_iter(), vm)?,
            ..Default::default()
        })
    }

    #[pymethod]
    fn symmetric_difference(
        &self,
        other: PyObjectRef,
        vm: &VirtualMachine,
    ) -> PyResult<PyFrozenSet> {
        Ok(PyFrozenSet {
            inner: self.inner.symmetric_difference(other, vm)?,
            ..Default::default()
        })
    }

    #[pymethod]
    fn issubset(&self, other: ArgIterable, vm: &VirtualMachine) -> PyResult<bool> {
        self.inner.issubset(other.as_object(), vm)
    }

    #[pymethod]
    fn issuperset(&self, other: ArgIterable, vm: &VirtualMachine) -> PyResult<bool> {
        self.inner.issuperset(other.as_object(), vm)
    }

    #[pymethod]
    fn isdisjoint(&self, other: ArgIterable, vm: &VirtualMachine) -> PyResult<bool> {
        self.inner.isdisjoint(other.as_object(), vm)
    }

    #[pymethod]
    fn __reduce__(
        zelf: PyRef<PyFrozenSet>,
        vm: &VirtualMachine,
    ) -> PyResult<(PyTypeRef, PyTupleRef, PyObjectRef)> {
        reduce_set(zelf.as_ref(), vm)
    }

    #[pyclassmethod]
    fn __class_getitem__(
        cls: PyTypeRef,
        object: PyObjectRef,
        vm: &VirtualMachine,
    ) -> PyResult<PyGenericAlias> {
        PyGenericAlias::from_args(cls, object, vm)
    }
}

impl AsSequence for PyFrozenSet {
    fn as_sequence() -> &'static PySequenceMethods {
        static AS_SEQUENCE: LazyLock<PySequenceMethods> = LazyLock::new(|| PySequenceMethods {
            length: atomic_func!(|seq, _vm| Ok(PyFrozenSet::sequence_downcast(seq).__len__())),
            contains: atomic_func!(
                |seq, needle, vm| PyFrozenSet::sequence_downcast(seq).contains(needle, vm)
            ),
            ..PySequenceMethods::NOT_IMPLEMENTED
        });
        &AS_SEQUENCE
    }
}

impl PyFrozenSet {
    #[inline]
    pub(super) fn hash_value(zelf: &crate::Py<Self>) -> PyHash {
        match zelf.hash.load(Ordering::Relaxed) {
            hash::SENTINEL => {
                let hash = zelf.inner.hash();
                match Radium::compare_exchange(
                    &zelf.hash,
                    hash::SENTINEL,
                    hash::fix_sentinel(hash),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => hash,
                    Err(prev_stored) => prev_stored,
                }
            }
            hash => hash,
        }
    }
}

impl Comparable for PyFrozenSet {
    fn cmp(
        zelf: &crate::Py<Self>,
        other: &PyObject,
        op: PyComparisonOp,
        vm: &VirtualMachine,
    ) -> PyResult<PyComparisonValue> {
        extract_set(other).map_or(Ok(PyComparisonValue::NotImplemented), |other| {
            Ok(zelf.inner.compare(other, op, vm)?.into())
        })
    }
}

impl Iterable for PyFrozenSet {
    fn iter(zelf: PyRef<Self>, vm: &VirtualMachine) -> PyResult {
        Ok(PySetIterator::new(zelf.into()).into_pyobject(vm))
    }
}

impl AsNumber for PyFrozenSet {
    fn as_number() -> &'static PyNumberMethods {
        static AS_NUMBER: PyNumberMethods = PyNumberMethods {
            // Binary ops check both operands are sets (like CPython's set_sub, etc.)
            // __rsub__ swaps operands. Result type follows first operand's type.
            subtract: Some(|a, b, vm| {
                if !PyRef::<PyAnySet>::check(a, vm) || !PyRef::<PyAnySet>::check(b, vm) {
                    return Ok(vm.ctx.not_implemented());
                }
                if let Some(a) = a.downcast_ref::<PyFrozenSet>() {
                    a.__sub__(b.to_owned(), vm).to_pyresult(vm)
                } else if let Some(a) = a.downcast_ref::<PySet>() {
                    // When called via __rsub__, a might be PySet - return set (not frozenset)
                    a.__sub__(b.to_owned(), vm).to_pyresult(vm)
                } else {
                    Ok(vm.ctx.not_implemented())
                }
            }),
            and: Some(|a, b, vm| {
                if !PyRef::<PyAnySet>::check(a, vm) || !PyRef::<PyAnySet>::check(b, vm) {
                    return Ok(vm.ctx.not_implemented());
                }
                if let Some(a) = a.downcast_ref::<PyFrozenSet>() {
                    a.__and__(b.to_owned(), vm).to_pyresult(vm)
                } else if let Some(a) = a.downcast_ref::<PySet>() {
                    a.__and__(b.to_owned(), vm).to_pyresult(vm)
                } else {
                    Ok(vm.ctx.not_implemented())
                }
            }),
            xor: Some(|a, b, vm| {
                if !PyRef::<PyAnySet>::check(a, vm) || !PyRef::<PyAnySet>::check(b, vm) {
                    return Ok(vm.ctx.not_implemented());
                }
                if let Some(a) = a.downcast_ref::<PyFrozenSet>() {
                    a.__xor__(b.to_owned(), vm).to_pyresult(vm)
                } else if let Some(a) = a.downcast_ref::<PySet>() {
                    a.__xor__(b.to_owned(), vm).to_pyresult(vm)
                } else {
                    Ok(vm.ctx.not_implemented())
                }
            }),
            or: Some(|a, b, vm| {
                if !PyRef::<PyAnySet>::check(a, vm) || !PyRef::<PyAnySet>::check(b, vm) {
                    return Ok(vm.ctx.not_implemented());
                }
                if let Some(a) = a.downcast_ref::<PyFrozenSet>() {
                    a.__or__(b.to_owned(), vm).to_pyresult(vm)
                } else if let Some(a) = a.downcast_ref::<PySet>() {
                    a.__or__(b.to_owned(), vm).to_pyresult(vm)
                } else {
                    Ok(vm.ctx.not_implemented())
                }
            }),
            ..PyNumberMethods::NOT_IMPLEMENTED
        };
        &AS_NUMBER
    }
}

impl PyFrozenSet {
    #[inline]
    fn repr_wtf8(zelf: &crate::Py<Self>, vm: &VirtualMachine) -> PyResult<Wtf8Buf> {
        let inner = &zelf.inner;
        let class = zelf.class();
        let class_name = class.name();
        if inner.len() == 0 {
            return Ok(Wtf8Buf::from(format!("{class_name}()")));
        }
        if let Some(_guard) = ReprGuard::enter(vm, zelf.as_object()) {
            inner.repr(Some(&class_name), vm)
        } else {
            Ok(Wtf8Buf::from(format!("{class_name}(...)")))
        }
    }
}

/// A borrowed view of either a set or a frozenset, including subclasses.
///
/// This is an erased header view, not a shared payload layout: every payload
/// access still downcasts to the actual alternative. It cannot be allocated as
/// a payload or constructed without checking the object.
#[repr(transparent)]
pub(crate) struct PyAnySet {
    object: PyObject,
}

// SAFETY: this owner contributes exactly one strong reference to the object.
unsafe impl Traverse for PyRef<PyAnySet> {
    fn traverse(&self, tracer: &mut TraverseFn<'_>) {
        tracer(self.as_object());
    }
}

impl Borrow<PyObject> for PyAnySet {
    #[inline(always)]
    fn borrow(&self) -> &PyObject {
        &self.object
    }
}

impl Borrow<PyAnySet> for PyRef<PyAnySet> {
    fn borrow(&self) -> &PyAnySet {
        self
    }
}

impl ToOwned for PyAnySet {
    type Owned = PyRef<Self>;

    fn to_owned(&self) -> PyRef<Self> {
        // SAFETY: this borrowed view already guarantees a set payload.
        unsafe { PyRef::<Self>::from_object_unchecked(self.object.to_owned()) }
    }
}

impl From<PyRef<PySet>> for PyRef<PyAnySet> {
    fn from(set: PyRef<PySet>) -> Self {
        // SAFETY: the typed owner guarantees the set alternative.
        unsafe { Self::from_object_unchecked(set.into()) }
    }
}

impl From<PyRef<PyFrozenSet>> for PyRef<PyAnySet> {
    fn from(set: PyRef<PyFrozenSet>) -> Self {
        // SAFETY: the typed owner guarantees the frozenset alternative.
        unsafe { Self::from_object_unchecked(set.into()) }
    }
}

impl From<PyRef<PyAnySet>> for PyObjectRef {
    fn from(set: PyRef<PyAnySet>) -> Self {
        set.into_object()
    }
}

impl PyAnySet {
    /// Check if object is a set or frozenset (including subclasses).
    /// Equivalent to CPython's PyAnySet_Check.
    fn check(obj: &PyObject, vm: &VirtualMachine) -> bool {
        let ctx = &vm.ctx;
        obj.fast_isinstance(ctx.types.set_type) || obj.fast_isinstance(ctx.types.frozenset_type)
    }

    fn as_inner(&self) -> &PySetInner {
        extract_set(&self.object).expect("PyAnySet is always PySet or PyFrozenSet")
    }
}

impl PyRef<PyAnySet> {
    fn check(obj: &PyObject, vm: &VirtualMachine) -> bool {
        PyAnySet::check(obj, vm)
    }
}

// SAFETY: PyRef<PyAnySet> is a transparent PyRef owner. A successful check proves
// both the Python class and the actual set/frozenset payload of this object.
unsafe impl TransmuteFromObject for PyRef<PyAnySet> {
    fn check(vm: &VirtualMachine, obj: &PyObject) -> PyResult<()> {
        if PyAnySet::check(obj, vm) && extract_set(obj).is_some() {
            Ok(())
        } else {
            Err(vm.new_type_error(format!(
                "{} is not a subtype of set or frozenset",
                obj.class()
            )))
        }
    }
}

impl TryFromObject for PyRef<PyAnySet> {
    fn try_from_object(vm: &VirtualMachine, obj: PyObjectRef) -> PyResult<Self> {
        <Self as TransmuteFromObject>::check(vm, &obj)?;
        // SAFETY: the shared checker proved the union view's payload invariant.
        Ok(unsafe { Self::from_object_unchecked(obj) })
    }
}

#[pyclass(module = false, name = "set_iterator", traverse, clear = false)]
pub(crate) struct PySetIterator {
    #[pytraverse(skip)]
    size: DictSize,
    /// Whether the set was found to have changed, which `setiter_iternext()`
    /// records by writing a size no set can have. Sticky: what it makes the
    /// iterator answer, it answers from then on.
    #[pytraverse(skip)]
    changed: PyAtomic<bool>,
    internal: PyMutex<PositionIterInternal<PyRef<PyAnySet>>>,
}

impl fmt::Debug for PySetIterator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // TODO: implement more detailed, non-recursive Debug formatter
        f.write_str("set_iterator")
    }
}

impl PyPayload for PySetIterator {
    #[inline]
    fn class(ctx: &Context) -> &'static Py<PyType> {
        ctx.types.set_iterator_type
    }
}

impl PySetIterator {
    fn new(set: PyRef<PyAnySet>) -> Self {
        Self {
            size: set.as_inner().content.size(),
            changed: Radium::new(false),
            internal: PyMutex::new(PositionIterInternal::new(set, 0)),
        }
    }
}

#[pyclass(flags(DISALLOW_INSTANTIATION), with(IterNext, Iterable))]
impl Py<PySetIterator> {
    #[pymethod]
    fn __length_hint__(&self) -> usize {
        // `setiter_len()` answers for a set it can no longer walk with nothing,
        // comparing the size it captured against the set's own every time it is
        // asked.
        if self.changed.load(Ordering::Relaxed) {
            return 0;
        }
        self.internal.lock().length_hint(|set| {
            if set.as_inner().content.size() == self.size {
                self.size.entries_size
            } else {
                0
            }
        })
    }

    #[pymethod]
    fn __reduce__(
        zelf: PyRef<PySetIterator>,
        vm: &VirtualMachine,
    ) -> PyResult<(PyObjectRef, (PyObjectRef,))> {
        let internal = zelf.internal.lock();
        Ok((
            builtins_iter(vm)?,
            (vm.ctx
                .new_list(match &internal.status {
                    IterStatus::Exhausted => vec![],
                    IterStatus::Active(set) => set
                        .as_inner()
                        .content
                        .keys()
                        .into_iter()
                        .skip(internal.position)
                        .collect(),
                })
                .into(),),
        ))
    }
}

impl SelfIter for PySetIterator {}
impl IterNext for PySetIterator {
    fn next(zelf: &crate::Py<Self>, vm: &VirtualMachine) -> PyResult<PyIterReturn> {
        locked_step(&zelf.internal, |internal| {
            let IterStatus::Active(set) = &internal.status else {
                return (Ok(PyIterReturn::StopIteration(None)), None);
            };
            let mutated = || vm.new_runtime_error("Set changed size during iteration");
            if zelf.changed.load(Ordering::Relaxed) {
                // The set is not looked at again once it has been found to
                // change: an iterator that has raised keeps raising.
                return (Err(mutated()), None);
            }
            let entry = set.as_inner().content.next_entry_checked(
                internal.position,
                &zelf.size,
                |key, ()| key.to_owned(),
            );
            match entry {
                Err(crate::dict_inner::DictChanged) => {
                    zelf.changed.store(true, Ordering::Relaxed);
                    (Err(mutated()), None)
                }
                Ok(Some((position, key))) => {
                    internal.position = position;
                    (Ok(PyIterReturn::Return(key)), None)
                }
                Ok(None) => (Ok(PyIterReturn::StopIteration(None)), internal.exhaust()),
            }
        })
    }
}

fn vectorcall_set(
    zelf_obj: &PyObject,
    args: Vec<PyObjectRef>,
    nargs: usize,
    kwnames: Option<&[PyObjectRef]>,
    vm: &VirtualMachine,
) -> PyResult {
    let zelf: &Py<PyType> = zelf_obj.downcast_ref().unwrap();
    let obj = PySet::default().into_ref_with_type(vm, zelf.to_owned())?;
    let func_args = FuncArgs::from_vectorcall_owned(args, nargs, kwnames);
    PySet::slot_init(obj.as_object(), func_args, vm)?;
    Ok(obj.into())
}

fn vectorcall_frozenset(
    zelf_obj: &PyObject,
    args: Vec<PyObjectRef>,
    nargs: usize,
    kwnames: Option<&[PyObjectRef]>,
    vm: &VirtualMachine,
) -> PyResult {
    let zelf: &Py<PyType> = zelf_obj.downcast_ref().unwrap();
    let func_args = FuncArgs::from_vectorcall_owned(args, nargs, kwnames);
    (zelf.slots.new.load().unwrap())(zelf.to_owned(), func_args, vm)
}

pub(crate) fn init(context: &'static Context) {
    PySet::extend_class(context, context.types.set_type);
    context
        .types
        .set_type
        .slots
        .constructor_vectorcall
        .store(Some(vectorcall_set));

    PyFrozenSet::extend_class(context, context.types.frozenset_type);
    context
        .types
        .frozenset_type
        .slots
        .constructor_vectorcall
        .store(Some(vectorcall_frozenset));

    PySetIterator::extend_class(context, context.types.set_iterator_type);
}

#[cfg(test)]
mod reference_tests {
    use super::*;

    #[test]
    fn set_gc_detaches_keys_for_deferred_release() {
        use crate::object::MaybeTraverse;

        fn check(mut set: impl MaybeTraverse, key: &PyObjectRef) {
            let mut visits = 0;
            set.try_traverse(&mut |child| {
                assert!(core::ptr::eq(child, &**key));
                visits += 1;
            });
            assert_eq!(visits, 1);
            let mut edges = Vec::new();
            set.try_clear(&mut edges);
            set.try_traverse(&mut |_| panic!("cleared set retained a key"));
            set.try_clear(&mut edges);
            assert_eq!(edges.len(), 1);
            assert!(core::ptr::eq(&*edges[0], &**key));
            assert_eq!(key.strong_count(), 2);
            drop(edges);
            assert_eq!(key.strong_count(), 1);
        }

        crate::Interpreter::without_stdlib(Default::default()).enter(|vm| {
            for frozen in [false, true] {
                let key: PyObjectRef = vm.ctx.new_int(1000).into();
                let inner = PySetInner::default();
                inner.add(&key, vm).unwrap();
                if frozen {
                    check(
                        PyFrozenSet {
                            inner,
                            ..Default::default()
                        },
                        &key,
                    );
                } else {
                    check(PySet { inner }, &key);
                }
            }
        });
    }

    #[test]
    fn set_gc_preserves_shared_table_edges() {
        crate::Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let key: PyObjectRef = vm.ctx.new_int(1000).into();
            let mut inner = PySetInner::default();
            inner.add(&key, vm).unwrap();
            let alias = inner.clone();
            inner.traverse(&mut |_| panic!("shared table edge counted"));
            alias.traverse(&mut |_| panic!("shared table edge counted"));
            let mut edges = Vec::new();
            Traverse::clear(&mut inner, &mut edges);
            assert!(edges.is_empty());
            assert!(alias.contains(&key, vm).unwrap());
            drop(alias);
            Traverse::clear(&mut inner, &mut edges);
            assert_eq!(inner.len(), 0);
            assert_eq!(edges.len(), 1);
        });
    }

    #[test]
    fn frozenset_gc_tracking_covers_native_construction() {
        crate::Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let key: PyObjectRef = vm.ctx.new_int(1000).into();
            let atomic = PyRef::new_ref(
                PyFrozenSet::from_iter(vm, [key.clone()]).unwrap(),
                vm.ctx.types.frozenset_type.to_owned(),
                None,
            );
            assert!(!atomic.as_object().is_gc_tracked());
            let nested = PyFrozenSet::from_iter(vm, [atomic.into()])
                .unwrap()
                .into_ref(&vm.ctx);
            assert!(!nested.as_object().is_gc_tracked());

            // A traversable key must keep the frozen owner visible to GC.
            let tuple: PyObjectRef = vm.ctx.new_tuple(vec![key.clone()]).into();
            let owner = PyFrozenSet::from_iter(vm, [tuple])
                .unwrap()
                .into_ref(&vm.ctx);
            assert!(owner.as_object().is_gc_tracked());

            let subclass = vm.ctx.new_class(
                None,
                "FrozenSubclass",
                vm.ctx.types.frozenset_type.to_owned(),
                Default::default(),
            );
            let subclass = PyFrozenSet::default()
                .into_ref_with_type(vm, subclass)
                .unwrap();
            assert!(subclass.as_object().is_gc_tracked());

            // A temporary native alias can still add traversable keys.
            let inner = PySetInner::default();
            inner.add(&key, vm).unwrap();
            let alias = inner.clone();
            let owner = PyFrozenSet {
                inner,
                ..Default::default()
            }
            .into_ref(&vm.ctx);
            assert!(owner.as_object().is_gc_tracked());
            drop(alias);
        });
    }

    #[test]
    fn anyset_reference_layout_and_ownership() {
        static_assertions::assert_not_impl_any!(PyAnySet: PyPayload);
        static_assertions::assert_type_eq_all!(
            <PyAnySet as crate::object::PyRefTarget>::Target,
            PyAnySet
        );
        static_assertions::assert_eq_size!(PyRef<PyAnySet>, PyObjectRef, Option<PyRef<PyAnySet>>);
        static_assertions::assert_eq_align!(PyRef<PyAnySet>, PyObjectRef);
        static_assertions::assert_eq_size!(PyAnySet, PyObject);
        static_assertions::assert_eq_align!(PyAnySet, PyObject);
        #[cfg(feature = "threading")]
        static_assertions::assert_impl_all!(PyRef<PyAnySet>: Send, Sync);
        #[cfg(not(feature = "threading"))]
        static_assertions::assert_not_impl_any!(PyRef<PyAnySet>: Send, Sync);

        // Allocate inside a VM so other tests cannot pin these objects in a GC snapshot.
        crate::Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let set: PyRef<PyAnySet> = PySet::default().into_ref(&vm.ctx).into();
            let frozen: PyRef<PyAnySet> = PyFrozenSet::default().into_ref(&vm.ctx).into();
            for owner in [set, frozen] {
                let object = owner.as_object() as *const PyObject;
                assert_eq!(owner.as_object().strong_count(), 1);
                let borrowed: &PyAnySet = &owner;
                assert!(core::ptr::eq(borrowed.as_object(), object));
                assert!(core::ptr::eq(
                    borrowed.as_inner(),
                    extract_set(owner.as_object()).unwrap()
                ));
                let copy = borrowed.to_owned();
                assert_eq!(owner.as_object().strong_count(), 2);
                let clone = owner.clone();
                assert_eq!(owner.as_object().strong_count(), 3);
                let erased = clone.into_object();
                assert_eq!(erased.strong_count(), 3);
                assert!(core::ptr::eq(&*erased, object));
                drop(copy);
                drop(owner);
                assert_eq!(erased.strong_count(), 1);
            }
        });
    }

    #[test]
    fn anyset_checked_reference_conversion() {
        crate::Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let set = PySet::default().into_pyobject(vm);
            let frozen = PyFrozenSet::default().into_pyobject(vm);
            for object in [set, frozen] {
                let owner = PyRef::<PyAnySet>::try_from_object(vm, object.clone()).unwrap();
                assert_eq!(object.strong_count(), 2);
                assert!(core::ptr::eq(owner.as_object(), &*object));
                let erased: PyObjectRef = owner.into();
                assert_eq!(object.strong_count(), 2);
                assert!(core::ptr::eq(&*erased, &*object));
                drop(erased);
                assert_eq!(object.strong_count(), 1);
            }
            let unrelated: PyObjectRef = vm.ctx.new_int(1000).into();
            let error = PyRef::<PyAnySet>::try_from_object(vm, unrelated.clone()).unwrap_err();
            assert!(error.fast_isinstance(vm.ctx.exceptions.type_error));
            assert_eq!(unrelated.strong_count(), 1);
        });
    }

    #[test]
    fn anyset_typed_tuple_views_and_refcounts() {
        use crate::builtins::PyTuple;
        type Typed = PyTuple<PyRef<PyAnySet>>;
        type Nested = PyTuple<PyRef<Typed>>;
        static_assertions::assert_not_impl_any!(PyObject: crate::object::PyTypedRefTarget);
        static_assertions::assert_impl_all!(PyAnySet: crate::object::PyTypedRefTarget);
        static_assertions::assert_impl_all!(Typed: crate::object::PyTypedRefTarget);
        static_assertions::assert_eq_size!(Typed, PyTuple);
        static_assertions::assert_eq_align!(Typed, PyTuple);
        static_assertions::assert_eq_size!(Py<Typed>, Py<PyTuple>);
        static_assertions::assert_eq_align!(Py<Typed>, Py<PyTuple>);

        crate::Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let set: PyRef<PyAnySet> = PySet::default().into_ref(&vm.ctx).into();
            let frozen: PyRef<PyAnySet> = PyFrozenSet::default().into_ref(&vm.ctx).into();
            let tuple = Typed::new_ref_typed(vec![set.clone(), frozen.clone()], &vm.ctx);
            assert_eq!(set.as_object().strong_count(), 2);
            assert_eq!(frozen.as_object().strong_count(), 2);
            assert!(
                tuple.as_slice()[0]
                    .as_object()
                    .downcast_ref::<PySet>()
                    .is_some()
            );
            assert!(
                tuple.as_slice()[1]
                    .as_object()
                    .downcast_ref::<PyFrozenSet>()
                    .is_some()
            );
            assert!(core::ptr::eq(
                tuple.as_slice()[0].as_inner(),
                set.as_inner()
            ));
            assert!(core::ptr::eq(
                tuple.as_slice()[1].as_inner(),
                frozen.as_inner()
            ));
            let erased = tuple.clone().into_untyped();
            assert!(core::ptr::eq(tuple.as_untyped(), &*erased));
            assert_eq!(erased.as_object().strong_count(), 2);
            let checked = erased.try_into_typed::<PyAnySet>(vm).unwrap();
            assert!(core::ptr::eq(&*checked, &*tuple));
            assert_eq!(checked.as_object().strong_count(), 2);
            let borrowed_copy = (*checked).to_owned();
            assert_eq!(tuple.as_object().strong_count(), 3);
            let nested: PyRef<Nested> = PyTuple::new_ref_typed(vec![borrowed_copy], &vm.ctx);
            assert!(core::ptr::eq(&*nested.as_slice()[0], &*tuple));
            let untyped: PyTupleRef = nested.into();
            assert_eq!(tuple.as_object().strong_count(), 3);
            drop(untyped);
            drop(checked);
            assert_eq!(tuple.as_object().strong_count(), 1);
            drop(tuple);
            assert_eq!(set.as_object().strong_count(), 1);
            assert_eq!(frozen.as_object().strong_count(), 1);
        });
    }

    #[test]
    fn anyset_typed_tuple_rejects_invalid_element_without_leaking() {
        use crate::builtins::PyTuple;
        crate::Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let set = PySet::default().into_pyobject(vm);
            let wrong: PyObjectRef = vm.ctx.new_int(1000).into();
            let tuple = PyTuple::new_ref(vec![set.clone(), wrong.clone()], &vm.ctx);
            let error = tuple.clone().try_into_typed::<PyAnySet>(vm).unwrap_err();
            assert!(error.fast_isinstance(vm.ctx.exceptions.type_error));
            assert_eq!(tuple.as_object().strong_count(), 1);
            assert!(core::ptr::eq(&*tuple.as_slice()[0], &*set));
            assert!(core::ptr::eq(&*tuple.as_slice()[1], &*wrong));
            assert_eq!(set.strong_count(), 2);
            assert_eq!(wrong.strong_count(), 2);
            drop(tuple);
            assert_eq!(set.strong_count(), 1);
            assert_eq!(wrong.strong_count(), 1);
        });
    }
}
