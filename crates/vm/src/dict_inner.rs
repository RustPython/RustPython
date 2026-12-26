//! Ordered dictionary implementation.
//! Inspired by: <https://morepypy.blogspot.com/2015/01/faster-more-memory-efficient-and-more.html>
//! And: <https://www.youtube.com/watch?v=p33CVV29OG8>
//! And: <http://code.activestate.com/recipes/578375/>

use crate::{
    AsObject, Py, PyExact, PyObject, PyObjectRef, PyRefExact, PyResult, VirtualMachine,
    builtins::{PyBytes, PyInt, PyStr, PyStrInterned, PyStrRef, PyUtf8Str, PyUtf8StrRef},
    convert::ToPyObject,
};
use crate::{
    common::{
        hash,
        lock::{PyRwLock, PyRwLockReadGuard, PyRwLockWriteGuard},
        wtf8::{Wtf8, Wtf8Buf},
    },
    object::{Traverse, TraverseFn},
};
use alloc::{collections::TryReserveError, fmt};
use core::mem::size_of;
use core::sync::atomic::{
    AtomicU32,
    Ordering::{AcqRel, Acquire, Relaxed, Release},
};
use num_traits::ToPrimitive;

// HashIndex is intended to be same size with hash::PyHash
// but it doesn't mean the values are compatible with actual PyHash value

/// hash value of an object returned by __hash__
type HashValue = hash::PyHash;
/// index calculated by resolving collision
type HashIndex = hash::PyUHash;
/// index into dict.indices
type IndexIndex = usize;
/// index into dict.entries
type EntryIndex = usize;

pub(crate) struct Dict<T = PyObjectRef> {
    inner: PyRwLock<DictInner<T>>,
    /// Keys-version stamp, assigned lazily by `assign_keys_version` and
    /// reset to 0 whenever the key set changes. Value-only updates keep it.
    ///
    /// A nonzero stamp identifies either a *shape* — an exact hole-free
    /// entry sequence of interned string keys, shared by every dict with
    /// that layout — or, when no shape is derivable, this dict's key set
    /// frozen at assignment time. Either way a stamp match guarantees the
    /// entry layout is exactly the one the stamp was issued for, so entry
    /// indexes cached against a stamp stay valid wherever the stamp matches.
    keys_version: AtomicU32,
}

/// Source of keys-version stamps. Allocated globally so a shape stamp and a
/// dict-unique stamp can never collide.
static KEYS_VERSION: AtomicU32 = AtomicU32::new(0);

/// Allocate a new keys-version stamp. Returns 0 once the stamp space is
/// exhausted; stamps are only allocated on specialization, so exhaustion is
/// unrealistic in practice.
/// Next keys-version stamp that [`next_keys_version`] would assign.
pub(crate) fn peek_next_keys_version() -> u32 {
    KEYS_VERSION.load(Relaxed).saturating_add(1)
}

fn next_keys_version() -> u32 {
    KEYS_VERSION
        .try_update(Relaxed, Relaxed, |v| v.checked_add(1))
        .map_or(0, |v| v + 1)
}

/// Largest key count eligible for a shared shape stamp.
const SHAPE_MAX_KEYS: usize = 32;
/// Shape registry slot count (power of two).
const SHAPE_TABLE_SIZE: usize = 1 << 12;
/// Linear-probe limit before giving up on registering a shape.
const SHAPE_MAX_PROBE: usize = 8;

/// A registered shape: the ordered interned-key-pointer sequence of a
/// hole-free dict, plus the stamp shared by every dict with that layout.
/// Interned strings are never freed, so the addresses are stable identities.
struct ShapeData {
    keys: Box<[usize]>,
    stamp: u32,
}

/// Lock-free registry mapping shapes to shared stamps. Fixed-size open
/// addressing; slots are installed with CAS and never removed, so a stamp
/// permanently means "exactly this entry sequence". Registered `ShapeData`
/// is intentionally leaked (bounded by the table size). Lock-free makes the
/// registry safe across fork() without reinitialization.
static SHAPE_TABLE: std::sync::LazyLock<Box<[core::sync::atomic::AtomicPtr<ShapeData>]>> =
    std::sync::LazyLock::new(|| {
        (0..SHAPE_TABLE_SIZE)
            .map(|_| core::sync::atomic::AtomicPtr::new(core::ptr::null_mut()))
            .collect()
    });

fn shape_stamp(shape: &[usize]) -> Option<u32> {
    use core::hash::BuildHasher;
    use core::sync::atomic::AtomicPtr;
    // The hasher seed must be process-stable so equal shapes always probe
    // the same slots.
    static SHAPE_HASHER: std::sync::LazyLock<rapidhash::quality::RandomState> =
        std::sync::LazyLock::new(Default::default);
    let hash = SHAPE_HASHER.hash_one(shape) as usize;
    let mut candidate: *mut ShapeData = core::ptr::null_mut();
    let mut result = None;
    for probe in 0..SHAPE_MAX_PROBE {
        let slot: &AtomicPtr<ShapeData> = &SHAPE_TABLE[(hash + probe) & (SHAPE_TABLE_SIZE - 1)];
        let mut installed = slot.load(Acquire);
        if installed.is_null() {
            if candidate.is_null() {
                let stamp = next_keys_version();
                if stamp == 0 {
                    break;
                }
                candidate = Box::into_raw(Box::new(ShapeData {
                    keys: shape.into(),
                    stamp,
                }));
            }
            match slot.compare_exchange(core::ptr::null_mut(), candidate, AcqRel, Acquire) {
                Ok(_) => {
                    // SAFETY: candidate was just leaked into the table.
                    result = Some(unsafe { (*candidate).stamp });
                    candidate = core::ptr::null_mut();
                    break;
                }
                Err(current) => installed = current,
            }
        }
        // SAFETY: non-null slots reference leaked ShapeData, never freed.
        let data = unsafe { &*installed };
        if *data.keys == *shape {
            result = Some(data.stamp);
            break;
        }
    }
    if !candidate.is_null() {
        // SAFETY: the candidate lost the race and was never shared.
        drop(unsafe { Box::from_raw(candidate) });
    }
    result
}

unsafe impl<T: Traverse> Traverse for Dict<T> {
    fn traverse(&self, tracer_fn: &mut TraverseFn<'_>) {
        self.inner.traverse(tracer_fn);
    }
}

impl<T> fmt::Debug for Dict<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Debug").finish()
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[repr(transparent)]
struct IndexEntry(i64);

impl IndexEntry {
    const FREE: Self = Self(-1);
    const DUMMY: Self = Self(-2);

    /// # Safety
    /// idx must not be one of FREE or DUMMY
    const unsafe fn from_index_unchecked(idx: usize) -> Self {
        debug_assert!((idx as isize) >= 0);
        Self(idx as i64)
    }

    const fn index(self) -> Option<usize> {
        if self.0 >= 0 {
            Some(self.0 as usize)
        } else {
            None
        }
    }
}

#[derive(Clone)]
struct DictInner<T> {
    used: usize,
    filled: usize,
    // Only private atomic relocations invalidate same-size reverse iteration.
    relocation_epoch: u64,
    indices: Vec<IndexEntry>,
    entries: Vec<Option<DictEntry<T>>>,
}

unsafe impl<T: Traverse> Traverse for DictInner<T> {
    fn traverse(&self, tracer_fn: &mut TraverseFn<'_>) {
        self.entries
            .iter()
            .map(|v| {
                if let Some(v) = v {
                    v.key.traverse(tracer_fn);
                    v.value.traverse(tracer_fn);
                }
            })
            .count();
    }
}

impl<T: Clone> Clone for Dict<T> {
    fn clone(&self) -> Self {
        let inner = self.read();
        if inner.used == 0 {
            return Self::default();
        }
        // Keep dense copies cheap, but do not carry mostly empty storage into
        // a new dictionary. pop_back can leave oversized indices without holes.
        let mut inner = if inner.used >= inner.entries.len() - inner.entries.len() / 3
            && (inner.indices.len() <= 8 || inner.used >= inner.indices.len() / 4)
        {
            inner.clone()
        } else {
            let mut copy = DictInner {
                used: inner.used,
                filled: inner.used,
                relocation_epoch: 0,
                indices: Vec::new(),
                entries: Vec::with_capacity(inner.used),
            };
            copy.entries
                .extend(inner.entries.iter().flatten().cloned().map(Some));
            copy.resize(inner.used * 2);
            copy
        };
        inner.relocation_epoch = 0;
        Self {
            inner: PyRwLock::new(inner),
            keys_version: AtomicU32::new(0),
        }
    }
}

impl<T> Default for Dict<T> {
    fn default() -> Self {
        Self {
            inner: PyRwLock::new(DictInner {
                used: 0,
                filled: 0,
                relocation_epoch: 0,
                indices: vec![IndexEntry::FREE; 8],
                entries: Vec::new(),
            }),
            keys_version: AtomicU32::new(0),
        }
    }
}

#[derive(Clone)]
struct DictEntry<T> {
    hash: HashValue,
    key: PyObjectRef,
    index: IndexIndex,
    value: T,
}
static_assertions::assert_eq_size!(DictEntry<PyObjectRef>, Option<DictEntry<PyObjectRef>>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DictSize {
    indices_size: usize,
    pub entries_size: usize,
    pub used: usize,
    filled: usize,
    relocation_epoch: u64,
}

impl DictSize {
    pub(crate) fn has_same_used_and_relocations(&self, other: &Self) -> bool {
        self.used == other.used && self.relocation_epoch == other.relocation_epoch
    }
}

/// The dict changed under an iterator holding an older [`DictSize`].
#[derive(Debug)]
pub(crate) struct DictChanged;

struct GenIndexes {
    idx: HashIndex,
    perturb: hash::PyUHash,
    mask: HashIndex,
}

impl GenIndexes {
    const fn new(hash: HashValue, mask: HashIndex) -> Self {
        let hash = hash as hash::PyUHash;
        Self {
            idx: hash,
            perturb: hash,
            mask,
        }
    }

    const fn next(&mut self) -> usize {
        let prev = self.idx;
        self.idx = prev
            .wrapping_mul(5)
            .wrapping_add(self.perturb)
            .wrapping_add(1);
        self.perturb >>= 5;
        prev & self.mask
    }
}

impl<T> DictInner<T> {
    fn resize(&mut self, new_size: usize) {
        // Never shrink below the initial minimum table size (8). Without this
        // floor, a dict/set that repeatedly adds and removes distinct keys
        // (e.g. asyncio's per-task bookkeeping sets) settles at a tiny table
        // after a resize and then re-triggers a resize on almost every single
        // insert afterward, turning O(1) inserts into a resize storm.
        let new_size = new_size.max(8);
        let new_size = {
            let mut i = 1;
            while i < new_size {
                i <<= 1;
            }
            i
        };
        // Compact away holes left by deleted entries. `entries` only ever
        // grows via `unchecked_push`, so a dict/set that repeatedly inserts
        // and removes distinct keys (e.g. asyncio's per-task bookkeeping
        // sets) would otherwise keep every tombstoned entry forever, making
        // this scan - and the dict's memory footprint - grow without bound
        // relative to the live key count. Compacting here mirrors CPython's
        // own compacting hash table and keeps entry positions dense, which
        // is required for the hole-free shape-stamp fast path below.
        if self.entries.len() != self.used {
            let mut compacted = Vec::with_capacity(self.used);
            compacted.extend(self.entries.drain(..).flatten().map(Some));
            self.entries = compacted;
        }
        self.indices = vec![IndexEntry::FREE; new_size];
        let mask = (new_size - 1) as HashIndex;
        for (entry_idx, entry) in self.entries.iter_mut().enumerate() {
            // SAFETY: compaction above removed every hole, so every slot is
            // occupied here.
            let entry = entry.as_mut().unwrap();
            let mut idxs = GenIndexes::new(entry.hash, mask);
            loop {
                let index_index = idxs.next();
                unsafe {
                    // Safety: index is always valid here
                    // index_index is generated by idxs
                    // entry_idx is saved one
                    let idx = self.indices.get_unchecked_mut(index_index);
                    if *idx == IndexEntry::FREE {
                        *idx = IndexEntry::from_index_unchecked(entry_idx);
                        entry.index = index_index;
                        break;
                    }
                }
            }
        }
        self.filled = self.used;
    }

    fn unchecked_push(
        &mut self,
        index: IndexIndex,
        hash_value: HashValue,
        key: PyObjectRef,
        value: T,
        index_entry: IndexEntry,
    ) -> usize {
        let entry = DictEntry {
            hash: hash_value,
            key,
            value,
            index,
        };
        let entry_index = self.entries.len();
        self.entries.push(Some(entry));
        self.indices[index] = unsafe {
            // SAFETY: entry_index is self.entries.len(). it never can
            // grow to `usize-2` because hash tables cannot full its index
            IndexEntry::from_index_unchecked(entry_index)
        };
        self.used += 1;
        if let IndexEntry::FREE = index_entry {
            self.filled += 1;
        }
        if let Some(new_size) = self.should_resize() {
            self.resize(new_size)
        }
        // A resize may compact holes out of `entries`, shifting earlier
        // positions, but the entry pushed above is always the last one.
        self.entries.len() - 1
    }

    const fn size(&self) -> DictSize {
        DictSize {
            indices_size: self.indices.len(),
            entries_size: self.entries.len(),
            used: self.used,
            filled: self.filled,
            relocation_epoch: self.relocation_epoch,
        }
    }

    #[inline]
    fn should_resize(&self) -> Option<usize> {
        // Count entry slots as well as index slots, like `dk_usable`: a push
        // that reuses a DUMMY index leaves `filled` alone but still takes a new
        // entry slot, so inserting and deleting one key would never compact.
        if self.filled.max(self.entries.len()) * 3 > self.indices.len() * 2 {
            Some(self.used * 2)
        } else {
            None
        }
    }

    #[inline]
    fn get_entry_checked(&self, idx: EntryIndex, index_index: IndexIndex) -> Option<&DictEntry<T>> {
        match self.entries.get(idx) {
            Some(Some(entry)) if entry.index == index_index => Some(entry),
            _ => None,
        }
    }
}

impl<T: Clone> Dict<T> {
    /// Current keys-version stamp, or 0 if none has been assigned since the
    /// last key-set change. Equal nonzero stamps guarantee an unchanged key
    /// set (values may differ).
    pub(crate) fn keys_version(&self) -> u32 {
        self.keys_version.load(Acquire)
    }

    /// Capture a module attribute's entry index and layout stamp together.
    /// Exact string keys and an absent `__getattr__` permit direct indexed reads.
    pub(crate) fn module_attr_cache(
        &self,
        name: &PyStrInterned,
        vm: &VirtualMachine,
    ) -> Option<(u32, u16)> {
        self.assign_keys_version();
        let inner = self.read();
        // Shared shape stamps can recur after an A -> B -> A layout change.
        // Read the stamp and resolve the index under the same guard.
        let version = self.keys_version.load(Acquire);
        if version == 0 {
            return None;
        }
        let mut index = None;
        for (entry_index, entry) in inner.entries.iter().enumerate() {
            let Some(entry) = entry else { continue };
            let key = entry.key.downcast_ref_if_exact::<PyStr>(vm)?;
            if key.as_wtf8().as_bytes() == b"__getattr__" {
                return None;
            }
            if key.as_wtf8() == name.as_wtf8() {
                index = Some(u16::try_from(entry_index).ok()?);
            }
        }
        Some((version, index?))
    }

    /// Concurrent specializations can publish an index from a different layout.
    /// Validate the name as well as the stamp before reading the cached entry.
    #[inline]
    pub(crate) fn get_cached_module_attr(
        &self,
        name: &PyStrInterned,
        version: usize,
        index: usize,
        vm: &VirtualMachine,
    ) -> Option<T> {
        let inner = self.read();
        if version == 0 || self.keys_version.load(Acquire) as usize != version {
            return None;
        }
        let entry = inner.entries.get(index)?.as_ref()?;
        if !name.key_is(&entry.key) {
            let key = entry.key.downcast_ref_if_exact::<PyStr>(vm)?;
            if key.as_wtf8() != name.as_wtf8() {
                return None;
            }
        }
        Some(entry.value.clone())
    }

    /// Return the current keys-version stamp, assigning one if none is set.
    /// Returns 0 only if no stamp could be allocated.
    ///
    /// When the dict is hole-free and all keys are interned strings, the
    /// stamp is the *shared shape stamp* for that exact key sequence, so
    /// dicts with identical layouts (e.g. instances of the same class built
    /// by the same `__init__`) carry equal stamps and one cached stamp or
    /// entry index serves them all. Otherwise a dict-unique stamp is used.
    ///
    /// The shape inspection and the stamp install happen under the inner
    /// read lock. Key-set changes reset the stamp under the write lock, so
    /// an installed stamp always attests the layout it was derived from.
    pub(crate) fn assign_keys_version(&self) -> u32 {
        let version = self.keys_version.load(Acquire);
        if version != 0 {
            return version;
        }
        let inner = self.read();
        // Re-check under the lock: a concurrent assign may have won.
        let version = self.keys_version.load(Acquire);
        if version != 0 {
            return version;
        }
        let new_version = Self::derive_shape_stamp(&inner).unwrap_or_else(next_keys_version);
        if new_version == 0 {
            return 0;
        }
        // Only install over 0 so an already-valid stamp is never replaced.
        match self
            .keys_version
            .compare_exchange(0, new_version, AcqRel, Acquire)
        {
            Ok(_) => new_version,
            Err(current) => current,
        }
    }

    /// Compute the shared shape stamp for the current layout, if it
    /// qualifies: hole-free entries, bounded size, all keys interned strings.
    fn derive_shape_stamp(inner: &DictInner<T>) -> Option<u32> {
        if inner.entries.len() != inner.used || inner.used > SHAPE_MAX_KEYS {
            return None;
        }
        let shape = inner
            .entries
            .iter()
            .map(|entry| {
                let key = &entry.as_ref()?.key;
                key.is_interned()
                    .then(|| key.as_ref() as *const PyObject as usize)
            })
            .collect::<Option<Vec<usize>>>()?;
        shape_stamp(&shape)
    }

    /// Reset the keys-version stamp on a key-set change (insert of a new
    /// key, deletion, or clear). Value-only updates keep the stamp.
    ///
    /// Must be called while holding the write lock, *before* the key set is
    /// modified: a lock-free stamp reader that still observes the old stamp
    /// then provably ran before the change became visible, so acting on the
    /// old key set is linearizable. A stamp assigned concurrently (between
    /// this reset and the mutation) can only be trusted by a caller whose
    /// subsequent probe serializes after the mutation through the inner
    /// lock, which then reflects the new key set. A nonzero stamp can match
    /// again only after the exact key layout it attests has been restored.
    fn invalidate_keys_version(&self) {
        self.keys_version.store(0, Release);
    }

    fn read(&self) -> PyRwLockReadGuard<'_, DictInner<T>> {
        self.inner.read()
    }

    fn write(&self) -> PyRwLockWriteGuard<'_, DictInner<T>> {
        self.inner.write()
    }

    /// Reserve space for known keys without changing an existing key layout.
    /// Only use on an unpublished dictionary: resizing must not race with a
    /// lookup that has already probed the old index table.
    pub(crate) fn reserve_for_empty(&self, capacity: usize) {
        if capacity == 0 {
            return;
        }
        let Some(index_capacity) = capacity
            .checked_add(capacity.div_ceil(2))
            .and_then(usize::checked_next_power_of_two)
        else {
            return;
        };
        let mut inner = self.write();
        if inner.filled != 0 || !inner.entries.is_empty() {
            return;
        }
        // Keep the usual incremental growth path if preallocation fails.
        if inner.entries.try_reserve_exact(capacity).is_err() {
            return;
        }
        let additional = index_capacity.saturating_sub(inner.indices.len());
        if additional != 0 && inner.indices.try_reserve_exact(additional).is_ok() {
            // Every existing index is FREE, so extending needs no rehash and
            // leaves the empty key layout and its version unchanged.
            inner.indices.resize(index_capacity, IndexEntry::FREE);
        }
    }

    /// Store a key.
    ///
    /// `hash` must be computed for `key` or read from [`Self::keys_with_hashes`]
    /// or [`Self::items_with_hashes`] or [`Self::next_entry_with_hash`] on a
    /// container holding this same key.
    /// A wrong hash lands the entry in a bucket no lookup probes, silently
    /// losing the key.
    pub(crate) fn insert<K>(
        &self,
        vm: &VirtualMachine,
        key: &K,
        hash: HashValue,
        value: T,
    ) -> PyResult<()>
    where
        K: DictKey + ?Sized,
    {
        self.insert_indexed(vm, key, hash, value)?;
        Ok(())
    }

    /// [`Self::insert`], also reporting the entry index it stored to.
    ///
    /// The index doubles as a `hint` for [`Self::get_hint`] /
    /// [`Self::insert_with_hint`], so a caller that wants one gets it from the
    /// store itself instead of probing the dict a second time.
    fn insert_indexed<K>(
        &self,
        vm: &VirtualMachine,
        key: &K,
        hash: HashValue,
        value: T,
    ) -> PyResult<usize>
    where
        K: DictKey + ?Sized,
    {
        let mut value = Some(value);
        let (stored_index, _removed) = self.with_slot_mut_prepared(
            vm,
            key,
            hash,
            Some(|| key.to_pyobject(vm)),
            |inner, (entry_index, index_index), prepared| {
                if let Some(index) = entry_index.index() {
                    let entry = inner.entries[index].as_mut().unwrap();
                    let removed = core::mem::replace(&mut entry.value, value.take().unwrap());
                    return (index, Some(removed));
                }
                let key = prepared.take().unwrap();
                self.invalidate_keys_version();
                let stored = inner.unchecked_push(
                    index_index,
                    hash,
                    key,
                    value.take().unwrap(),
                    entry_index,
                );
                (stored, None)
            },
        )?;
        Ok(stored_index)
    }

    /// [`Self::insert`] for membership. Same hash contract.
    pub(crate) fn contains<K: DictKey + ?Sized>(
        &self,
        vm: &VirtualMachine,
        key: &K,
        hash: HashValue,
    ) -> PyResult<bool> {
        let (entry, _) = self.lookup(vm, key, hash, None)?;
        Ok(entry.index().is_some())
    }

    /// Retrieve a key. Same hash contract as [`Self::insert`].
    #[cfg_attr(feature = "flame-it", flame("Dict"))]
    pub(crate) fn get<K: DictKey + ?Sized>(
        &self,
        vm: &VirtualMachine,
        key: &K,
        hash: HashValue,
    ) -> PyResult<Option<T>> {
        self._get_inner(vm, key, hash)
    }

    /// Return a stable entry hint for `key` if present.
    ///
    /// The hint is the internal entry index and can be used with
    /// [`Self::get_hint`]. It is invalidated by dict mutations.
    pub(crate) fn hint_for_key<K: DictKey + ?Sized>(
        &self,
        vm: &VirtualMachine,
        key: &K,
        hash: HashValue,
    ) -> PyResult<Option<u16>> {
        let (entry, _) = self.lookup(vm, key, hash, None)?;
        let Some(index) = entry.index() else {
            return Ok(None);
        };
        Ok(u16::try_from(index).ok())
    }

    /// Retrieve a key along with its entry index, for hint caching.
    ///
    /// Same as [`Self::get`], but on a hit also returns the entry index
    /// usable as a `hint` for [`Self::get_hint`] (`None` if it doesn't fit).
    pub(crate) fn get_with_hint<K: DictKey + ?Sized>(
        &self,
        vm: &VirtualMachine,
        key: &K,
        hash: HashValue,
    ) -> PyResult<Option<(T, Option<u16>)>> {
        let ((entry, _), value) =
            self.lookup_extract(vm, key, hash, None, |entry| entry.value.clone())?;
        let hint = entry.index().and_then(|index| u16::try_from(index).ok());
        Ok(value.map(|value| (value, hint)))
    }

    /// Replace the value at entry index `hint` if that entry's key is
    /// identical to `key`, otherwise fall back to a full probing store.
    ///
    /// On a hint miss, returns a refreshed hint for the key (`None` when the
    /// hint hit or no hint is representable).
    pub(crate) fn insert_with_hint<K: DictKey + ?Sized>(
        &self,
        vm: &VirtualMachine,
        key: &K,
        hash: HashValue,
        hint: usize,
        value: T,
    ) -> PyResult<Option<u16>> {
        let value = {
            let mut inner = self.write();
            match inner.entries.get_mut(hint) {
                Some(Some(entry)) if key.key_is(&entry.key) => {
                    let _removed = core::mem::replace(&mut entry.value, value);
                    drop(inner);
                    // defer dec RC until after the lock is released
                    return Ok(None);
                }
                _ => value,
            }
        };
        let stored = self.insert_indexed(vm, key, hash, value)?;
        Ok(u16::try_from(stored).ok())
    }

    /// Fast path lookup using a cached entry index (`hint`).
    ///
    /// Returns `None` if the hint is stale or its key is not identical to `key`.
    pub(crate) fn get_hint<K: DictKey + ?Sized>(&self, key: &K, hint: usize) -> Option<T> {
        let inner = self.read();
        let entry = inner.entries.get(hint)?.as_ref()?;
        key.key_is(&entry.key).then(|| entry.value.clone())
    }

    /// Read an entry directly when a cached keys-version still describes the
    /// dictionary layout. The version is rechecked while holding the read lock
    /// so the entry index and value are observed from the same key-set state.
    #[inline]
    pub(crate) fn get_index_if_keys_version(&self, version: u32, index: usize) -> Option<T> {
        let inner = self.read();
        if self.keys_version.load(Acquire) != version {
            return None;
        }
        inner
            .entries
            .get(index)
            .and_then(Option::as_ref)
            .map(|entry| entry.value.clone())
    }

    fn _get_inner<K: DictKey + ?Sized>(
        &self,
        vm: &VirtualMachine,
        key: &K,
        hash: HashValue,
    ) -> PyResult<Option<T>> {
        let ret = loop {
            let (entry, index_index) =
                match self.lookup_extract(vm, key, hash, None, |entry| entry.value.clone())? {
                    // Read under the probe's own guard: nothing to re-check.
                    (_, Some(value)) => break Some(value),
                    (lookup, None) => lookup,
                };
            if let Some(index) = entry.index() {
                let inner = self.read();
                if let Some(entry) = inner.get_entry_checked(index, index_index) {
                    // The dict was not changed since we did lookup
                    break Some(entry.value.clone());
                }

                // The dict was changed since we did lookup. Let's try again.
            } else {
                break None;
            }
        };
        Ok(ret)
    }

    pub(crate) fn get_chain<K: DictKey + ?Sized>(
        &self,
        other: &Self,
        vm: &VirtualMachine,
        key: &K,
        hash: HashValue,
    ) -> PyResult<Option<T>> {
        if let Some(x) = self._get_inner(vm, key, hash)? {
            Ok(Some(x))
        } else {
            other._get_inner(vm, key, hash)
        }
    }

    pub(crate) fn clear(&self) {
        let _removed = {
            let mut inner = self.write();
            self.invalidate_keys_version();
            inner.indices.clear();
            inner.indices.resize(8, IndexEntry::FREE);
            inner.used = 0;
            inner.filled = 0;
            // defer dec rc
            core::mem::take(&mut inner.entries)
        };
    }

    /// Fill an empty dict with a copy of `source`'s table, so that no key has
    /// to be looked up again. Returns whether it did: a dict that already has
    /// keys, or a source with holes or oversized storage, is left to the caller.
    pub(crate) fn clone_into_empty(&self, source: &Self) -> bool
    where
        T: Clone,
    {
        if core::ptr::eq(self, source) || self.read().used != 0 {
            return false;
        }
        let mut replacement = {
            let source = source.read();
            if source.used == 0
                || source.used != source.entries.len()
                || (source.indices.len() > 8 && source.used < source.indices.len() / 4)
            {
                return false;
            }
            source.clone()
        };
        let _removed = {
            let mut inner = self.write();
            // Another thread may have stored a key since the check above.
            if inner.used != 0 {
                drop(inner);
                return false;
            }
            self.invalidate_keys_version();
            // Relocation history belongs to this dict, not the copied table.
            replacement.relocation_epoch = inner.relocation_epoch;
            core::mem::replace(&mut *inner, replacement)
        };
        true
    }

    /// Install an owned table, releasing the old entries after unlocking.
    pub(crate) fn replace_contents(&self, other: Self) {
        let mut replacement = other.inner.into_inner();
        let _removed = {
            let mut inner = self.write();
            self.invalidate_keys_version();
            // Relocation history belongs to this dict, not the incoming table.
            replacement.relocation_epoch = inner.relocation_epoch;
            core::mem::replace(&mut *inner, replacement)
        };
    }

    /// Delete a key. Same hash contract as [`Self::insert`].
    pub(crate) fn delete<K>(&self, vm: &VirtualMachine, key: &K, hash: HashValue) -> PyResult<()>
    where
        K: DictKey + ?Sized,
    {
        if self.remove_if_exists(vm, key, hash)?.is_some() {
            Ok(())
        } else {
            Err(vm.new_key_error(key.to_pyobject(vm)))
        }
    }

    pub(crate) fn delete_if_exists<K>(
        &self,
        vm: &VirtualMachine,
        key: &K,
        hash: HashValue,
    ) -> PyResult<bool>
    where
        K: DictKey + ?Sized,
    {
        self.remove_if_exists(vm, key, hash)
            .map(|opt| opt.is_some())
    }

    pub(crate) fn delete_if<K, F>(
        &self,
        vm: &VirtualMachine,
        key: &K,
        hash: HashValue,
        pred: F,
    ) -> PyResult<bool>
    where
        K: DictKey + ?Sized,
        F: Fn(&T) -> PyResult<bool>,
    {
        self.remove_if(vm, key, hash, pred).map(|opt| opt.is_some())
    }

    pub(crate) fn remove_if_exists<K>(
        &self,
        vm: &VirtualMachine,
        key: &K,
        hash: HashValue,
    ) -> PyResult<Option<T>>
    where
        K: DictKey + ?Sized,
    {
        self.remove_if(vm, key, hash, |_| Ok(true))
    }

    /// pred should be VERY CAREFUL about what it does as it is called while
    /// the dict's internal mutex is held. Same hash contract as [`Self::insert`].
    pub(crate) fn remove_if<K, F>(
        &self,
        vm: &VirtualMachine,
        key: &K,
        hash: HashValue,
        pred: F,
    ) -> PyResult<Option<T>>
    where
        K: DictKey + ?Sized,
        F: Fn(&T) -> PyResult<bool>,
    {
        loop {
            let ((entry_index, index_index), found) =
                self.lookup_extract(vm, key, hash, None, |entry| entry.key.clone())?;
            let (Some(entry_index), Some(found)) = (entry_index.index(), found) else {
                return Ok(None);
            };
            let mut inner = self.write();
            // Compaction can move another key to the same entry and index
            // slots, so the slots alone don't identify the entry.
            let Some(entry) = inner
                .get_entry_checked(entry_index, index_index)
                .filter(|entry| entry.key.is(&found))
            else {
                // The dict was changed since we did lookup. Let's try again.
                continue;
            };
            if !pred(&entry.value)? {
                return Ok(None);
            }
            self.invalidate_keys_version();
            inner.indices[index_index] = IndexEntry::DUMMY;
            inner.used -= 1;
            let removed = inner.entries[entry_index].take();
            // Release the removed key and `found` after the guard.
            drop(inner);
            return Ok(removed.map(|entry| entry.value));
        }
    }

    /// Delete an existing key or insert a missing key. Same hash contract as
    /// [`Self::insert`].
    pub(crate) fn delete_or_insert(
        &self,
        vm: &VirtualMachine,
        key: &PyObject,
        hash: HashValue,
        value: T,
    ) -> PyResult<()> {
        // Set symmetric difference performs a discard followed by an add.
        // The second lookup is observable through equality callbacks.
        let removed = self.with_slot_mut(vm, key, hash, |inner, (entry, index_index)| {
            let index = entry.index()?;
            self.invalidate_keys_version();
            inner.indices[index_index] = IndexEntry::DUMMY;
            inner.used -= 1;
            inner.entries[index].take()
        })?;
        if removed.is_none() {
            self.insert(vm, key, hash, value)?;
        }
        Ok(())
    }

    /// Get the value for `key`, inserting `default()` if it is absent.
    /// Same hash contract as [`Self::insert`].
    pub(crate) fn setdefault<K, F>(
        &self,
        vm: &VirtualMachine,
        key: &K,
        hash: HashValue,
        default: F,
    ) -> PyResult<T>
    where
        K: DictKey + ?Sized,
        F: FnOnce() -> T,
    {
        self.setdefault_entry(vm, key, hash, default)
            .map(|(_, value)| value)
    }

    pub(crate) fn setdefault_entry<K, F>(
        &self,
        vm: &VirtualMachine,
        key: &K,
        hash: HashValue,
        default: F,
    ) -> PyResult<(PyObjectRef, T)>
    where
        K: DictKey + ?Sized,
        F: FnOnce() -> T,
    {
        self.with_slot_mut_prepared(
            vm,
            key,
            hash,
            Some(|| {
                // Preserve lazy factory-before-key ordering, outside the guard.
                let value = default();
                (key.to_pyobject(vm), value)
            }),
            |inner, (index_entry, index_index), prepared| {
                if let Some(index) = index_entry.index() {
                    let entry = inner.entries[index].as_ref().unwrap();
                    return (entry.key.clone(), entry.value.clone());
                }
                let (key, value) = prepared.take().unwrap();
                let ret = (key.clone(), value.clone());
                self.invalidate_keys_version();
                inner.unchecked_push(index_index, hash, key, value, index_entry);
                ret
            },
        )
    }

    pub(crate) fn len(&self) -> usize {
        self.read().used
    }

    pub(crate) fn size(&self) -> DictSize {
        self.read().size()
    }

    /// Step to the first live entry at or after `position`, verifying the size
    /// against `old` under the same read guard.
    ///
    /// `project` runs under that guard, so it must not run Python or take
    /// another dict lock; it is there so an iterator clones only the field it
    /// keeps rather than both the key and the value.
    pub(crate) fn next_entry_checked<R>(
        &self,
        position: EntryIndex,
        old: &DictSize,
        project: impl FnOnce(&PyObject, &T) -> R,
    ) -> Result<Option<(usize, R)>, DictChanged> {
        self.next_entry_checked_by(position, old, PartialEq::eq, project)
    }

    /// Dictionary iterators allow ordinary same-used key replacement, while
    /// set iterators retain the stricter layout check above.
    pub(crate) fn next_dict_entry_checked<R>(
        &self,
        position: EntryIndex,
        old: &DictSize,
        project: impl FnOnce(&PyObject, &T) -> R,
    ) -> Result<Option<(usize, R)>, DictChanged> {
        self.next_entry_checked_by(
            position,
            old,
            DictSize::has_same_used_and_relocations,
            project,
        )
    }

    fn next_entry_checked_by<R>(
        &self,
        mut position: EntryIndex,
        old: &DictSize,
        unchanged: impl FnOnce(&DictSize, &DictSize) -> bool,
        project: impl FnOnce(&PyObject, &T) -> R,
    ) -> Result<Option<(usize, R)>, DictChanged> {
        let inner = self.read();
        if !unchanged(&inner.size(), old) {
            return Err(DictChanged);
        }
        loop {
            let Some(entry) = inner.entries.get(position) else {
                return Ok(None);
            };
            position += 1;
            if let Some(entry) = entry {
                return Ok(Some((position, project(&entry.key, &entry.value))));
            }
        }
    }

    /// Step backward, validating the live size and private relocation history
    /// under the same read guard. Ordinary same-size mutations may change layout.
    pub(crate) fn prev_entry_checked<R>(
        &self,
        mut position: EntryIndex,
        old: &DictSize,
        project: impl FnOnce(&PyObject, &T) -> R,
    ) -> Result<Option<(usize, R)>, DictChanged> {
        let inner = self.read();
        if !inner.size().has_same_used_and_relocations(old) {
            return Err(DictChanged);
        }
        loop {
            let Some(entry) = inner.entries.get(position) else {
                return Ok(None);
            };
            if let Some(entry) = entry {
                return Ok(Some((position, project(&entry.key, &entry.value))));
            }
            if position == 0 {
                return Ok(None);
            }
            position -= 1;
        }
    }

    pub(crate) fn next_entry(&self, position: EntryIndex) -> Option<(usize, PyObjectRef, T)> {
        self.next_entry_with_hash(position)
            .map(|(position, key, value, _)| (position, key, value))
    }

    pub(crate) fn next_entry_with_hash(
        &self,
        mut position: EntryIndex,
    ) -> Option<(usize, PyObjectRef, T, HashValue)> {
        let inner = self.read();
        loop {
            let entry = inner.entries.get(position)?;
            position += 1;
            if let Some(entry) = entry {
                break Some((position, entry.key.clone(), entry.value.clone(), entry.hash));
            }
        }
    }

    pub(crate) fn len_from_entry_index(&self, position: EntryIndex) -> usize {
        self.read().entries.len().saturating_sub(position)
    }

    /// Inspect keys without allocating or cloning their references.
    /// The predicate must not run Python or mutate this table.
    pub(crate) fn any_key(&self, mut predicate: impl FnMut(&PyObject) -> bool) -> bool {
        self.read()
            .entries
            .iter()
            .flatten()
            .any(|entry| predicate(&entry.key))
    }

    pub(crate) fn keys(&self) -> Vec<PyObjectRef> {
        self.read()
            .entries
            .iter()
            .filter_map(|v| v.as_ref().map(|v| v.key.clone()))
            .collect()
    }

    // Reserve for live entries while holding one read guard. These projections
    // only clone references, so no Python callback can run under the guard.
    fn try_snapshot<R>(
        &self,
        project: impl Fn(&DictEntry<T>) -> R,
    ) -> Result<Vec<R>, TryReserveError> {
        let inner = self.read();
        let mut snapshot = Vec::new();
        snapshot.try_reserve_exact(inner.used)?;
        snapshot.extend(inner.entries.iter().flatten().map(project));
        Ok(snapshot)
    }

    pub(crate) fn try_keys(&self) -> Result<Vec<PyObjectRef>, TryReserveError> {
        self.try_snapshot(|entry| entry.key.clone())
    }

    pub(crate) fn try_values(&self) -> Result<Vec<T>, TryReserveError> {
        self.try_snapshot(|entry| entry.value.clone())
    }

    pub(crate) fn try_items(&self) -> Result<Vec<(PyObjectRef, T)>, TryReserveError> {
        self.try_snapshot(|entry| (entry.key.clone(), entry.value.clone()))
    }

    /// All keys paired with the hash stored in their entry, for feeding
    /// [`Self::insert`] without re-calling `__hash__`.
    pub(crate) fn keys_with_hashes(&self) -> Vec<(PyObjectRef, HashValue)> {
        self.read()
            .entries
            .iter()
            .filter_map(|v| v.as_ref().map(|v| (v.key.clone(), v.hash)))
            .collect()
    }

    pub(crate) fn values(&self) -> Vec<T> {
        self.read()
            .entries
            .iter()
            .filter_map(|v| v.as_ref().map(|v| v.value.clone()))
            .collect()
    }

    pub(crate) fn items(&self) -> Vec<(PyObjectRef, T)> {
        self.read()
            .entries
            .iter()
            .filter_map(|v| v.as_ref().map(|v| (v.key.clone(), v.value.clone())))
            .collect()
    }

    pub(crate) fn items_with_hashes(&self) -> Vec<(PyObjectRef, T, HashValue)> {
        self.read()
            .entries
            .iter()
            .filter_map(|v| v.as_ref().map(|v| (v.key.clone(), v.value.clone(), v.hash)))
            .collect()
    }

    /// Fold the length and stored hashes under one read lock; neither callback
    /// may run Python or release owned Python references.
    pub(crate) fn fold_hashes<Acc, Init, Fold>(&self, init: Init, f: Fold) -> Acc
    where
        Init: FnOnce(usize) -> Acc,
        Fold: FnMut(Acc, HashValue) -> Acc,
    {
        let inner = self.read();
        let init = init(inner.used);
        inner
            .entries
            .iter()
            .filter_map(|v| v.as_ref().map(|v| v.hash))
            .fold(init, f)
    }

    /// Lookup the index for the given key.
    #[cfg_attr(feature = "flame-it", flame("Dict"))]
    fn lookup<K: DictKey + ?Sized>(
        &self,
        vm: &VirtualMachine,
        key: &K,
        hash_value: HashValue,
        lock: Option<PyRwLockReadGuard<'_, DictInner<T>>>,
    ) -> PyResult<LookupResult> {
        let (ret, _) = self.lookup_extract(vm, key, hash_value, lock, |_| ())?;
        Ok(ret)
    }

    /// [`Self::lookup`], additionally reading the matched entry under the
    /// probe's guard, after any equality callback has been revalidated.
    ///
    /// Key identity is the common case and is decided while the read guard is
    /// still held. After equality, the current entry is read under the guard
    /// that revalidated it, without a second lookup by stale coordinates.
    /// `extract` therefore runs under the guard and must not run Python. It is
    /// called only after reacquiring the guard when `key_eq` runs Python.
    #[cfg_attr(feature = "flame-it", flame("Dict"))]
    fn lookup_extract<'a, K: DictKey + ?Sized, R>(
        &'a self,
        vm: &VirtualMachine,
        key: &K,
        hash_value: HashValue,
        mut lock: Option<PyRwLockReadGuard<'a, DictInner<T>>>,
        extract: impl Fn(&DictEntry<T>) -> R,
    ) -> PyResult<(LookupResult, Option<R>)> {
        let mut idxs = None;
        let mut free_slot = None;
        loop {
            let (entry_key, ret, indices_ptr, indices_len) = {
                let inner = lock.take().unwrap_or_else(|| self.read());
                let mask = (inner.indices.len() - 1) as HashIndex;
                let idxs = idxs.get_or_insert_with(|| GenIndexes::new(hash_value, mask));
                if idxs.mask != mask {
                    // Dict was resized since last probe, restart
                    *idxs = GenIndexes::new(hash_value, mask);
                    free_slot = None;
                }
                loop {
                    let index_index = idxs.next();
                    let index_entry = *unsafe {
                        // Safety: index_index is generated
                        inner.indices.get_unchecked(index_index)
                    };
                    match index_entry {
                        IndexEntry::DUMMY => {
                            if free_slot.is_none() {
                                free_slot = Some(index_index);
                            }
                        }
                        IndexEntry::FREE => {
                            let idxs = match free_slot {
                                Some(free) => (IndexEntry::DUMMY, free),
                                None => (IndexEntry::FREE, index_index),
                            };
                            return Ok((idxs, None));
                        }
                        idx => {
                            let entry = unsafe {
                                // Safety: DUMMY and FREE are already handled above.
                                // i is always valid and entry always exists.
                                let i = idx.index().unwrap_unchecked();
                                inner.entries.get_unchecked(i).as_ref().unwrap_unchecked()
                            };
                            let ret = (idx, index_index);

                            #[expect(
                                clippy::redundant_else,
                                reason = "Keeping the empty `else` block here for documentation"
                            )]
                            if key.key_is(&entry.key) {
                                return Ok((ret, Some(extract(entry))));
                            } else if entry.hash == hash_value {
                                break (
                                    entry.key.clone(),
                                    ret,
                                    inner.indices.as_ptr(),
                                    inner.indices.len(),
                                );
                            } else {
                                // entry mismatch
                            }
                        }
                    }
                    // warn!("Perturb value: {}", i);
                }
            };

            // Equality and releasing its temporary key can both run Python.
            // Drop the owner before checking the table, without holding a lock.
            let entry_key_id = entry_key.get_id();
            let equal = key.key_eq(vm, &entry_key);
            drop(entry_key);
            let equal = equal?;
            let inner = self.read();
            let entry = inner
                .get_entry_checked(ret.0.index().unwrap(), ret.1)
                .filter(|entry| {
                    inner.indices.as_ptr() == indices_ptr
                        && inner.indices.len() == indices_len
                        && inner.indices.get(ret.1) == Some(&ret.0)
                        && entry.hash == hash_value
                        && entry.key.get_id() == entry_key_id
                });
            let Some(entry) = entry else {
                // A callback may recycle the same entry and bucket for a
                // different key, or rebuild the table around the same key.
                idxs = None;
                free_slot = None;
                continue;
            };
            if equal {
                return Ok((ret, Some(extract(entry))));
            }
            // Hash collision: continue probing the unchanged table.
            lock = Some(inner);
        }
    }

    /// Retrieve and delete a key. Same hash contract as [`Self::insert`].
    pub(crate) fn pop<K: DictKey + ?Sized>(
        &self,
        vm: &VirtualMachine,
        key: &K,
        hash_value: HashValue,
    ) -> PyResult<Option<T>> {
        self.remove_if_exists(vm, key, hash_value)
    }

    // Locate an entry and mutate it under one guard. The operation must not
    // run Python or drop owned Python references while the guard is held.
    fn with_entry_mut<K: DictKey + ?Sized, R>(
        &self,
        vm: &VirtualMachine,
        key: &K,
        hash_value: HashValue,
        update: impl FnOnce(&mut DictInner<T>, EntryIndex) -> R,
    ) -> PyResult<Option<R>> {
        let mut update = Some(update);
        self.with_slot_mut(vm, key, hash_value, |inner, (entry, _)| {
            entry
                .index()
                .map(|index| update.take().unwrap()(inner, index))
        })
    }

    // Probe and commit under one guard, including when the key is absent.
    // The callback must not run Python, allocate Python objects, or drop owned
    // Python references (including unused captures) while the guard is held.
    fn with_slot_mut<K: DictKey + ?Sized, R>(
        &self,
        vm: &VirtualMachine,
        key: &K,
        hash_value: HashValue,
        update: impl FnOnce(&mut DictInner<T>, LookupResult) -> R,
    ) -> PyResult<R> {
        self.with_slot_mut_prepared(vm, key, hash_value, None::<fn() -> ()>, |inner, slot, _| {
            update(inner, slot)
        })
    }

    // Preparation may run Python, but only after absence was established and
    // the guard released. Retain that probe's witnesses so an unchanged route
    // does not repeat equality. Unused preparation/captures stay outside guards.
    fn with_slot_mut_prepared<K: DictKey + ?Sized, P, F: FnOnce() -> P, R>(
        &self,
        vm: &VirtualMachine,
        key: &K,
        hash_value: HashValue,
        mut prepare: Option<F>,
        update: impl FnOnce(&mut DictInner<T>, LookupResult, &mut Option<P>) -> R,
    ) -> PyResult<R> {
        struct ProbeWitness {
            index_index: IndexIndex,
            entry_index: IndexEntry,
            key: Option<(HashValue, PyObjectRef)>,
        }

        impl ProbeWitness {
            fn matches<T>(&self, inner: &DictInner<T>) -> bool {
                inner.indices.get(self.index_index) == Some(&self.entry_index)
                    && self.key.as_ref().is_none_or(|(hash, key)| {
                        inner
                            .get_entry_checked(self.entry_index.index().unwrap(), self.index_index)
                            .is_some_and(|entry| entry.hash == *hash && entry.key.is(key))
                    })
            }
        }

        let mut prepared = None;
        let mut pending_vacancy: Option<(LookupResult, IndexIndex)> = None;
        let mut idxs = None;
        let mut free_slot = None;
        let mut prefix = Vec::<ProbeWitness>::new();
        let mut compared: Option<(EntryIndex, IndexIndex, PyObjectRef, bool)> = None;
        let mut initial_guard = Some(self.write());
        {
            let inner = initial_guard.as_mut().unwrap();
            let mut probes = GenIndexes::new(hash_value, (inner.indices.len() - 1) as HashIndex);
            // An identity-only update cannot run Python or invalidate a probe.
            // Avoid allocating witnesses for unrelated bucket collisions. Once
            // equality or key preparation may run Python, use the full path
            // below, retaining the guard while restarting the probe.
            loop {
                let index_index = probes.next();
                let index_entry = inner.indices[index_index];
                match index_entry {
                    IndexEntry::FREE => break,
                    IndexEntry::DUMMY => continue,
                    _ => {}
                }
                let entry = inner.entries[index_entry.index().unwrap()]
                    .as_ref()
                    .unwrap();
                if key.key_is(&entry.key) {
                    return Ok(update(inner, (index_entry, index_index), &mut prepared));
                }
                if entry.hash == hash_value {
                    break;
                }
            }
        }
        'lookup: loop {
            // Keep the compared key alive until after the guard is released,
            // including when equality cleared the dictionary and recycled its
            // entry and bucket for a different key.
            let comparison = compared.take();
            let mut inner = initial_guard.take().unwrap_or_else(|| self.write());
            let mask = (inner.indices.len() - 1) as HashIndex;
            let probes = idxs.get_or_insert_with(|| GenIndexes::new(hash_value, mask));
            if probes.mask != mask {
                drop(inner);
                prefix.clear();
                idxs = None;
                free_slot = None;
                pending_vacancy = None;
                continue;
            }
            if let Some((slot, terminal_free)) = pending_vacancy.take() {
                // The terminal FREE matters even when insertion chose an earlier
                // DUMMY. Every preceding occupied/DUMMY bucket is witnessed.
                if inner.indices.get(terminal_free) == Some(&IndexEntry::FREE)
                    && prefix.iter().all(|witness| witness.matches(&inner))
                {
                    let result = update(&mut inner, slot, &mut prepared);
                    return Ok(result);
                }
                drop(inner);
                prefix.clear();
                idxs = None;
                free_slot = None;
                continue;
            }
            let matched = if let Some((entry_index, index_index, candidate, equal)) = &comparison {
                let valid = inner.indices.get(*index_index).and_then(|i| i.index())
                    == Some(*entry_index)
                    && inner
                        .get_entry_checked(*entry_index, *index_index)
                        .is_some_and(|entry| entry.hash == hash_value && entry.key.is(candidate));
                // A false comparison can survive while another previously
                // probed bucket changes (including after nested compaction).
                // Revalidate the whole prefix before continuing past it.
                let prefix_valid = *equal || prefix.iter().all(|witness| witness.matches(&inner));
                if !valid || !prefix_valid {
                    drop(inner);
                    prefix.clear();
                    idxs = None;
                    free_slot = None;
                    continue;
                }
                equal.then_some((inner.indices[*index_index], *index_index))
            } else {
                None
            };
            let mut terminal_free = None;
            let slot = match matched {
                Some(slot) => slot,
                None => loop {
                    let index_index = probes.next();
                    let index_entry = inner.indices[index_index];
                    match index_entry {
                        IndexEntry::FREE => {
                            terminal_free = Some(index_index);
                            break free_slot.map_or((IndexEntry::FREE, index_index), |index| {
                                (IndexEntry::DUMMY, index)
                            });
                        }
                        IndexEntry::DUMMY => {
                            if free_slot.is_none() {
                                free_slot = Some(index_index);
                            }
                            prefix.push(ProbeWitness {
                                index_index,
                                entry_index: index_entry,
                                key: None,
                            });
                            continue;
                        }
                        _ => {}
                    }
                    let entry_index = index_entry.index().unwrap();
                    let entry = inner.entries[entry_index].as_ref().unwrap();
                    if key.key_is(&entry.key) {
                        break (index_entry, index_index);
                    }
                    prefix.push(ProbeWitness {
                        index_index,
                        entry_index: index_entry,
                        key: Some((entry.hash, entry.key.clone())),
                    });
                    if entry.hash == hash_value {
                        let candidate = entry.key.clone();
                        drop(inner);
                        drop(comparison);
                        let equal = key.key_eq(vm, &candidate)?;
                        compared = Some((entry_index, index_index, candidate, equal));
                        continue 'lookup;
                    }
                },
            };
            if slot.0.index().is_none() && prepare.is_some() {
                pending_vacancy = Some((slot, terminal_free.unwrap()));
                drop(inner);
                drop(comparison);
                prepared = Some(prepare.take().unwrap()());
                continue;
            }
            let result = update(&mut inner, slot, &mut prepared);
            return Ok(result);
        }
    }

    /// Retrieve a value while revalidating keys after equality callbacks.
    /// Unlike a raw lookup result, the returned value cannot refer to a slot
    /// cleared and recycled by reentrant Python code.
    pub(crate) fn get_reentrant<K: DictKey + ?Sized>(
        &self,
        vm: &VirtualMachine,
        key: &K,
        hash: HashValue,
    ) -> PyResult<Option<T>> {
        self.with_entry_mut(vm, key, hash, |inner, index| {
            inner.entries[index].as_ref().unwrap().value.clone()
        })
    }

    /// Move an existing entry to the end and return its current value without
    /// making the key temporarily absent. Equality runs unlocked.
    pub(crate) fn move_to_end<K: DictKey + ?Sized>(
        &self,
        vm: &VirtualMachine,
        key: &K,
        hash: HashValue,
    ) -> PyResult<Option<T>> {
        self.with_entry_mut(vm, key, hash, |inner, entry_index| {
            let value = inner.entries[entry_index].as_ref().unwrap().value.clone();
            if inner.entries[entry_index + 1..].iter().any(Option::is_some) {
                // Reserve before taking the entry. No reader can observe an
                // absent entry, and no hashing, equality or finalizer runs in
                // this critical section.
                inner.entries.reserve(1);
                self.invalidate_keys_version();
                inner.relocation_epoch = inner.relocation_epoch.wrapping_add(1);
                let entry = inner.entries[entry_index].take().unwrap();
                let new_index = inner.entries.len();
                inner.indices[entry.index] = unsafe {
                    // SAFETY: new_index is a valid nonnegative entry index.
                    IndexEntry::from_index_unchecked(new_index)
                };
                inner.entries.push(Some(entry));
                let holes = inner.entries.len() - inner.used;
                if holes >= 2 && holes >= inner.used {
                    // Moves do not check ordinary insertion's resize threshold,
                    // so it cannot bound their accumulated holes.
                    let indices_size = inner.indices.len();
                    inner.resize(indices_size);
                }
            }
            value
        })
    }

    // Replace only a still-matching value. The predicate must not run Python.
    // Keep both the replacement and removed value alive outside the guard.
    pub(crate) fn replace_if<K: DictKey + ?Sized>(
        &self,
        vm: &VirtualMachine,
        key: &K,
        hash: HashValue,
        replacement: T,
        matches: impl FnOnce(&T) -> bool,
    ) -> PyResult<bool> {
        let removed = self.with_entry_mut(vm, key, hash, |inner, index| {
            let entry = inner.entries[index].as_mut().unwrap();
            matches(&entry.value).then(|| core::mem::replace(&mut entry.value, replacement.clone()))
        })?;
        Ok(removed.flatten().is_some())
    }

    pub(crate) fn pop_back(&self) -> Option<(PyObjectRef, T)> {
        let inner = &mut *self.write();
        let entry = loop {
            let entry = inner.entries.pop()?;
            if let Some(entry) = entry {
                break entry;
            }
        };
        self.invalidate_keys_version();
        inner.used -= 1;
        *unsafe {
            // entry.index always refers valid index
            inner.indices.get_unchecked_mut(entry.index)
        } = IndexEntry::DUMMY;
        Some((entry.key, entry.value))
    }

    pub(crate) fn sizeof(&self) -> usize {
        let inner = self.read();
        size_of::<Self>()
            + size_of::<DictInner<T>>()
            + inner.indices.len() * size_of::<i64>()
            + inner.entries.len() * size_of::<DictEntry<T>>()
    }

    /// Pop all entries from the dict, returning (key, value) pairs.
    /// This is used for circular reference resolution in GC.
    /// Requires &mut self to avoid lock contention.
    pub(crate) fn drain_entries(&mut self) -> impl Iterator<Item = (PyObjectRef, T)> + '_ {
        self.keys_version.store(0, Release);
        let inner = self.inner.get_mut();
        inner.used = 0;
        inner.filled = 0;
        inner.indices.iter_mut().for_each(|i| *i = IndexEntry::FREE);
        inner.entries.drain(..).flatten().map(|e| (e.key, e.value))
    }
}

type LookupResult = (IndexEntry, IndexIndex);

/// Types implementing this trait can be used to index
/// the dictionary. Typical use-cases are:
/// - PyObjectRef -> arbitrary python type used as key
/// - str -> string reference used as key, this is often used internally
pub trait DictKey {
    type Owned: ToPyObject;
    fn _to_owned(&self, vm: &VirtualMachine) -> Self::Owned;
    fn to_pyobject(&self, vm: &VirtualMachine) -> PyObjectRef {
        self._to_owned(vm).to_pyobject(vm)
    }
    fn key_hash(&self, vm: &VirtualMachine) -> PyResult<HashValue>;
    fn key_is(&self, other: &PyObject) -> bool;
    /// Compare the stored entry (`other_key`) with this lookup key, in that order.
    fn key_eq(&self, vm: &VirtualMachine, other_key: &PyObject) -> PyResult<bool>;
    fn key_as_isize(&self, vm: &VirtualMachine) -> PyResult<isize>;
}

/// Implement trait for PyObjectRef such that we can use python objects
/// to index dictionaries.
impl DictKey for PyObject {
    type Owned = PyObjectRef;
    #[inline(always)]
    fn _to_owned(&self, _vm: &VirtualMachine) -> Self::Owned {
        self.to_owned()
    }

    #[inline(always)]
    fn key_hash(&self, vm: &VirtualMachine) -> PyResult<HashValue> {
        self.hash(vm)
    }

    #[inline(always)]
    fn key_is(&self, other: &PyObject) -> bool {
        self.is(other)
    }

    #[inline(always)]
    fn key_eq(&self, vm: &VirtualMachine, other_key: &PyObject) -> PyResult<bool> {
        if self.is(other_key) {
            return Ok(true);
        }
        // Fast path mirroring CPython's `lookdict`: two exact `int`s compare
        // equal by value without going through the generic rich-compare
        // dispatch (`__eq__` slot lookup, `NotImplemented` handling, etc).
        // Only applies when *both* sides are exactly `int` - a subclass may
        // override `__eq__`.
        if self.class().is(vm.ctx.types.int_type) && other_key.class().is(vm.ctx.types.int_type) {
            // SAFETY: just checked both classes are exactly `int`.
            let a = unsafe { self.downcast_unchecked_ref::<PyInt>() };
            let b = unsafe { other_key.downcast_unchecked_ref::<PyInt>() };
            return Ok(a.as_bigint() == b.as_bigint());
        }
        vm.bool_eq(other_key, self)
    }

    #[inline]
    fn key_as_isize(&self, vm: &VirtualMachine) -> PyResult<isize> {
        self.try_index(vm)?.try_to_primitive(vm)
    }
}

impl DictKey for Py<PyStr> {
    type Owned = PyStrRef;
    #[inline(always)]
    fn _to_owned(&self, _vm: &VirtualMachine) -> Self::Owned {
        self.to_owned()
    }

    #[inline]
    fn key_hash(&self, vm: &VirtualMachine) -> PyResult<HashValue> {
        Ok(self.hash(vm))
    }

    #[inline(always)]
    fn key_is(&self, other: &PyObject) -> bool {
        self.is(other)
    }

    fn key_eq(&self, vm: &VirtualMachine, other_key: &PyObject) -> PyResult<bool> {
        if self.is(other_key) {
            Ok(true)
        } else if let Some(pystr) = other_key.downcast_ref_if_exact::<PyStr>(vm) {
            Ok(self.as_wtf8() == pystr.as_wtf8())
        } else {
            vm.bool_eq(other_key, self.as_object())
        }
    }

    #[inline(always)]
    fn key_as_isize(&self, vm: &VirtualMachine) -> PyResult<isize> {
        self.as_object().key_as_isize(vm)
    }
}

impl DictKey for Py<PyUtf8Str> {
    type Owned = PyUtf8StrRef;
    #[inline(always)]
    fn _to_owned(&self, _vm: &VirtualMachine) -> Self::Owned {
        self.to_owned()
    }

    #[inline]
    fn key_hash(&self, vm: &VirtualMachine) -> PyResult<HashValue> {
        self.as_pystr().key_hash(vm)
    }

    #[inline(always)]
    fn key_is(&self, other: &PyObject) -> bool {
        self.as_pystr().key_is(other)
    }

    fn key_eq(&self, vm: &VirtualMachine, other_key: &PyObject) -> PyResult<bool> {
        self.as_pystr().key_eq(vm, other_key)
    }

    #[inline(always)]
    fn key_as_isize(&self, vm: &VirtualMachine) -> PyResult<isize> {
        self.as_pystr().key_as_isize(vm)
    }
}

impl DictKey for PyStrInterned {
    type Owned = PyRefExact<PyStr>;

    #[inline]
    fn _to_owned(&self, _vm: &VirtualMachine) -> Self::Owned {
        let zelf: &'static Self = unsafe { &*(self as *const _) };
        zelf.to_exact()
    }

    #[inline]
    fn key_hash(&self, vm: &VirtualMachine) -> PyResult<HashValue> {
        (**self).key_hash(vm)
    }

    #[inline]
    fn key_is(&self, other: &PyObject) -> bool {
        (**self).key_is(other)
    }

    #[inline]
    fn key_eq(&self, vm: &VirtualMachine, other_key: &PyObject) -> PyResult<bool> {
        (**self).key_eq(vm, other_key)
    }

    #[inline]
    fn key_as_isize(&self, vm: &VirtualMachine) -> PyResult<isize> {
        (**self).key_as_isize(vm)
    }
}

impl DictKey for PyExact<PyStr> {
    type Owned = PyRefExact<PyStr>;

    #[inline]
    fn _to_owned(&self, _vm: &VirtualMachine) -> Self::Owned {
        self.to_owned()
    }

    #[inline(always)]
    fn key_hash(&self, vm: &VirtualMachine) -> PyResult<HashValue> {
        (**self).key_hash(vm)
    }

    #[inline(always)]
    fn key_is(&self, other: &PyObject) -> bool {
        (**self).key_is(other)
    }

    #[inline(always)]
    fn key_eq(&self, vm: &VirtualMachine, other_key: &PyObject) -> PyResult<bool> {
        (**self).key_eq(vm, other_key)
    }

    #[inline(always)]
    fn key_as_isize(&self, vm: &VirtualMachine) -> PyResult<isize> {
        (**self).key_as_isize(vm)
    }
}

// AsRef<str> fit this case but not possible in rust 1.46

/// Implement trait for the str type, so that we can use strings
/// to index dictionaries.
impl DictKey for str {
    type Owned = String;

    #[inline(always)]
    fn _to_owned(&self, _vm: &VirtualMachine) -> Self::Owned {
        self.to_owned()
    }

    #[inline]
    fn key_hash(&self, _vm: &VirtualMachine) -> PyResult<HashValue> {
        // follow a similar route as the hashing of PyStrRef
        Ok(crate::vm::hash_secret().hash_str(self))
    }

    #[inline(always)]
    fn key_is(&self, _other: &PyObject) -> bool {
        // No matter who the other pyobject is, we are never the same thing, since
        // we are a str, not a pyobject.
        false
    }

    fn key_eq(&self, vm: &VirtualMachine, other_key: &PyObject) -> PyResult<bool> {
        if let Some(pystr) = other_key.downcast_ref_if_exact::<PyStr>(vm) {
            Ok(pystr.as_wtf8() == self)
        } else {
            // Fall back to PyObjectRef implementation.
            let s = vm.ctx.new_str(self);
            s.key_eq(vm, other_key)
        }
    }

    fn key_as_isize(&self, vm: &VirtualMachine) -> PyResult<isize> {
        Err(vm.new_type_error("'str' object cannot be interpreted as an integer"))
    }
}

impl DictKey for String {
    type Owned = Self;

    #[inline]
    fn _to_owned(&self, _vm: &VirtualMachine) -> Self::Owned {
        self.clone()
    }

    fn key_hash(&self, vm: &VirtualMachine) -> PyResult<HashValue> {
        self.as_str().key_hash(vm)
    }

    fn key_is(&self, other: &PyObject) -> bool {
        self.as_str().key_is(other)
    }

    fn key_eq(&self, vm: &VirtualMachine, other_key: &PyObject) -> PyResult<bool> {
        self.as_str().key_eq(vm, other_key)
    }

    fn key_as_isize(&self, vm: &VirtualMachine) -> PyResult<isize> {
        self.as_str().key_as_isize(vm)
    }
}

impl DictKey for Wtf8 {
    type Owned = Wtf8Buf;

    #[inline(always)]
    fn _to_owned(&self, _vm: &VirtualMachine) -> Self::Owned {
        self.to_owned()
    }

    #[inline]
    fn key_hash(&self, _vm: &VirtualMachine) -> PyResult<HashValue> {
        // follow a similar route as the hashing of PyStrRef
        Ok(crate::vm::hash_secret().hash_wtf8(self))
    }

    #[inline(always)]
    fn key_is(&self, _other: &PyObject) -> bool {
        // No matter who the other pyobject is, we are never the same thing, since
        // we are a str, not a pyobject.
        false
    }

    fn key_eq(&self, vm: &VirtualMachine, other_key: &PyObject) -> PyResult<bool> {
        if let Some(pystr) = other_key.downcast_ref_if_exact::<PyStr>(vm) {
            Ok(pystr.as_wtf8() == self)
        } else {
            // Fall back to PyObjectRef implementation.
            let s = vm.ctx.new_str(self);
            s.key_eq(vm, other_key)
        }
    }

    fn key_as_isize(&self, vm: &VirtualMachine) -> PyResult<isize> {
        Err(vm.new_type_error("'str' object cannot be interpreted as an integer"))
    }
}

impl DictKey for Wtf8Buf {
    type Owned = Self;

    #[inline]
    fn _to_owned(&self, _vm: &VirtualMachine) -> Self::Owned {
        self.clone()
    }

    fn key_hash(&self, vm: &VirtualMachine) -> PyResult<HashValue> {
        (**self).key_hash(vm)
    }

    fn key_is(&self, other: &PyObject) -> bool {
        (**self).key_is(other)
    }

    fn key_eq(&self, vm: &VirtualMachine, other_key: &PyObject) -> PyResult<bool> {
        (**self).key_eq(vm, other_key)
    }

    fn key_as_isize(&self, vm: &VirtualMachine) -> PyResult<isize> {
        (**self).key_as_isize(vm)
    }
}

impl DictKey for [u8] {
    type Owned = Vec<u8>;

    #[inline(always)]
    fn _to_owned(&self, _vm: &VirtualMachine) -> Self::Owned {
        self.to_owned()
    }

    #[inline]
    fn key_hash(&self, _vm: &VirtualMachine) -> PyResult<HashValue> {
        // follow a similar route as the hashing of PyStrRef
        Ok(crate::vm::hash_secret().hash_bytes(self))
    }

    #[inline(always)]
    fn key_is(&self, _other: &PyObject) -> bool {
        // No matter who the other pyobject is, we are never the same thing, since
        // we are a str, not a pyobject.
        false
    }

    fn key_eq(&self, vm: &VirtualMachine, other_key: &PyObject) -> PyResult<bool> {
        if let Some(pystr) = other_key.downcast_ref_if_exact::<PyBytes>(vm) {
            Ok(pystr.as_bytes() == self)
        } else {
            // Fall back to PyObjectRef implementation.
            let s = vm.ctx.new_bytes(self.to_vec());
            s.as_object().key_eq(vm, other_key)
        }
    }

    fn key_as_isize(&self, vm: &VirtualMachine) -> PyResult<isize> {
        Err(vm.new_type_error("'str' object cannot be interpreted as an integer"))
    }
}

impl DictKey for Vec<u8> {
    type Owned = Self;

    #[inline]
    fn _to_owned(&self, _vm: &VirtualMachine) -> Self::Owned {
        self.clone()
    }

    fn key_hash(&self, vm: &VirtualMachine) -> PyResult<HashValue> {
        self.as_slice().key_hash(vm)
    }

    fn key_is(&self, other: &PyObject) -> bool {
        self.as_slice().key_is(other)
    }

    fn key_eq(&self, vm: &VirtualMachine, other_key: &PyObject) -> PyResult<bool> {
        self.as_slice().key_eq(vm, other_key)
    }

    fn key_as_isize(&self, vm: &VirtualMachine) -> PyResult<isize> {
        self.as_slice().key_as_isize(vm)
    }
}

impl DictKey for usize {
    type Owned = Self;

    #[inline]
    fn _to_owned(&self, _vm: &VirtualMachine) -> Self::Owned {
        *self
    }

    fn key_hash(&self, _vm: &VirtualMachine) -> PyResult<HashValue> {
        Ok(hash::hash_usize(*self))
    }

    fn key_is(&self, _other: &PyObject) -> bool {
        false
    }

    fn key_eq(&self, vm: &VirtualMachine, other_key: &PyObject) -> PyResult<bool> {
        if let Some(int) = other_key.downcast_ref_if_exact::<PyInt>(vm) {
            if let Some(i) = int.as_bigint().to_usize() {
                Ok(i == *self)
            } else {
                Ok(false)
            }
        } else {
            let int = vm.ctx.new_int(*self);
            vm.bool_eq(other_key, int.as_ref())
        }
    }

    fn key_as_isize(&self, _vm: &VirtualMachine) -> PyResult<isize> {
        Ok(*self as isize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Interpreter, common::ascii};

    fn hash_key<K: DictKey + ?Sized>(vm: &VirtualMachine, key: &K) -> HashValue {
        key.key_hash(vm).unwrap()
    }

    #[test]
    fn unicode_key_adapters_match_python_strings() {
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            for text in ["é", "∑", "𐀀"] {
                let string = vm.ctx.new_str(text);
                assert_eq!(hash_key(vm, text), string.hash(vm));
                assert_eq!(hash_key(vm, <&Wtf8>::from(text)), string.hash(vm));
            }
        });
    }

    #[test]
    fn minimum_hash_probing_terminates() {
        let mut probes = GenIndexes::new(hash::PyHash::MIN, 7);
        let mut seen = 0u8;
        for _ in 0..usize::BITS + 8 {
            seen |= 1 << probes.next();
        }
        assert_eq!(seen, u8::MAX);
    }

    fn assert_table_invariants<T: Clone>(dict: &Dict<T>) {
        let inner = dict.read();
        assert_eq!(inner.entries.iter().flatten().count(), inner.used);
        assert_eq!(
            inner
                .indices
                .iter()
                .filter(|index| index.index().is_some())
                .count(),
            inner.used
        );
        assert_eq!(
            inner
                .indices
                .iter()
                .filter(|index| **index != IndexEntry::FREE)
                .count(),
            inner.filled
        );
        for (index, entry) in inner.entries.iter().enumerate() {
            let Some(entry) = entry else { continue };
            assert_eq!(inner.indices[entry.index].index(), Some(index));
            let mut probes = GenIndexes::new(entry.hash, (inner.indices.len() - 1) as HashIndex);
            let mut reached = false;
            // After the finite perturb prefix, probing visits the entire table.
            for _ in 0..inner.indices.len() + 64 {
                let bucket = probes.next();
                assert_ne!(inner.indices[bucket], IndexEntry::FREE);
                if bucket == entry.index {
                    reached = true;
                    break;
                }
            }
            assert!(reached, "live entry must be reachable before a free bucket");
        }
        for (bucket, index) in inner.indices.iter().enumerate() {
            if let Some(index) = index.index() {
                assert_eq!(inner.entries[index].as_ref().unwrap().index, bucket);
            }
        }
    }

    #[test]
    fn insertion_paths_preserve_table_invariants() {
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let dict = Dict::default();
            let initial_buckets = dict.read().indices.len();
            for key in 0..16usize {
                dict.insert(vm, &key, hash_key(vm, &key), key).unwrap();
                assert_table_invariants(&dict);
            }
            assert!(dict.read().indices.len() > initial_buckets);
            let key: PyObjectRef = vm.ctx.new_int(3).into();
            let hash = hash_key(vm, &3usize);
            dict.delete_or_insert(vm, &key, hash, 30).unwrap();
            assert_table_invariants(&dict);
            let filled = dict.read().filled;
            dict.delete_or_insert(vm, &key, hash, 30).unwrap();
            assert_eq!(dict.read().filled, filled);
            assert_table_invariants(&dict);
            dict.insert(vm, &3usize, hash, 31).unwrap();
            assert_eq!(dict.get(vm, &3usize, hash).unwrap(), Some(31));
            assert_eq!(dict.setdefault(vm, &3usize, hash, || 32).unwrap(), 31);
            let (_, value) = dict
                .setdefault_entry(vm, &17usize, hash_key(vm, &17usize), || 17)
                .unwrap();
            assert_eq!(value, 17);
            assert_eq!(dict.len(), 17);
            assert_table_invariants(&dict);
        });
    }

    #[test]
    fn identity_update_across_bucket_collisions() {
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let dict = Dict::default();
            let first: PyObjectRef = vm.ctx.new_int(0).into();
            let second: PyObjectRef = vm.ctx.new_int(8).into();
            let first_hash = hash_key(vm, &*first);
            let second_hash = hash_key(vm, &*second);
            let mask = dict.read().indices.len() - 1;
            assert_ne!(first_hash, second_hash);
            assert_eq!(first_hash as usize & mask, second_hash as usize & mask);
            dict.insert(vm, &*first, first_hash, 1).unwrap();
            dict.insert(vm, &*second, second_hash, 2).unwrap();
            dict.insert(vm, &*second, second_hash, 3).unwrap();
            assert_eq!(dict.get(vm, &*second, second_hash).unwrap(), Some(3));
            assert_eq!(dict.len(), 2);
            assert_table_invariants(&dict);

            dict.delete(vm, &*first, first_hash).unwrap();
            dict.insert(vm, &*second, second_hash, 4).unwrap();
            assert_eq!(dict.get(vm, &*second, second_hash).unwrap(), Some(4));
            assert_eq!(dict.len(), 1);
            assert_table_invariants(&dict);
        });
    }

    #[test]
    fn insertion_reprobes_after_native_key_preparation() {
        struct PreparingKey<'a> {
            dict: &'a Dict<usize>,
            conversions: core::cell::Cell<usize>,
        }
        impl DictKey for PreparingKey<'_> {
            type Owned = usize;
            fn _to_owned(&self, vm: &VirtualMachine) -> usize {
                self.conversions.set(self.conversions.get() + 1);
                assert_eq!(self.conversions.get(), 1);
                for key in 0..16usize {
                    self.dict.insert(vm, &key, hash_key(vm, &key), key).unwrap();
                }
                64
            }
            fn key_hash(&self, vm: &VirtualMachine) -> PyResult<HashValue> {
                64usize.key_hash(vm)
            }
            fn key_is(&self, _other: &PyObject) -> bool {
                false
            }
            fn key_eq(&self, vm: &VirtualMachine, other: &PyObject) -> PyResult<bool> {
                64usize.key_eq(vm, other)
            }
            fn key_as_isize(&self, _vm: &VirtualMachine) -> PyResult<isize> {
                Ok(64)
            }
        }
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let dict = Dict::default();
            let initial_buckets = dict.read().indices.len();
            let key = PreparingKey {
                dict: &dict,
                conversions: core::cell::Cell::new(0),
            };
            dict.insert(vm, &key, hash_key(vm, &key), 64).unwrap();
            assert_eq!(key.conversions.get(), 1);
            assert!(dict.read().indices.len() > initial_buckets);
            assert_eq!(dict.len(), 17);
            assert_eq!(
                dict.get(vm, &64usize, hash_key(vm, &64usize)).unwrap(),
                Some(64)
            );
            assert_table_invariants(&dict);
        });
    }

    #[test]
    fn setdefault_reprobes_after_native_factory_inserts_winner() {
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let dict = Dict::default();
            let calls = core::cell::Cell::new(0);
            let hash = hash_key(vm, &64usize);
            let (key, value) = dict
                .setdefault_entry(vm, &64usize, hash, || {
                    calls.set(calls.get() + 1);
                    for key in 0..16usize {
                        dict.insert(vm, &key, hash_key(vm, &key), key).unwrap();
                    }
                    dict.insert(vm, &64usize, hash, 77).unwrap();
                    99
                })
                .unwrap();
            assert_eq!(calls.get(), 1);
            assert_eq!(value, 77);
            assert!(64usize.key_eq(vm, &key).unwrap());
            assert_eq!(dict.get(vm, &64usize, hash).unwrap(), Some(77));
            assert_eq!(dict.len(), 17);
            assert_table_invariants(&dict);
        });
    }

    #[test]
    fn insertion_preparation_keeps_unchanged_comparison() {
        struct CountedKey {
            key: PyObjectRef,
            comparisons: core::cell::Cell<usize>,
            preparations: core::cell::Cell<usize>,
        }
        impl DictKey for CountedKey {
            type Owned = PyObjectRef;
            fn _to_owned(&self, _vm: &VirtualMachine) -> PyObjectRef {
                self.preparations.set(self.preparations.get() + 1);
                self.key.clone()
            }
            fn key_hash(&self, vm: &VirtualMachine) -> PyResult<HashValue> {
                self.key.key_hash(vm)
            }
            fn key_is(&self, other: &PyObject) -> bool {
                self.key.is(other)
            }
            fn key_eq(&self, vm: &VirtualMachine, other: &PyObject) -> PyResult<bool> {
                self.comparisons.set(self.comparisons.get() + 1);
                self.key.key_eq(vm, other)
            }
            fn key_as_isize(&self, vm: &VirtualMachine) -> PyResult<isize> {
                self.key.key_as_isize(vm)
            }
        }
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            // Exact native integers with equal hashes, without Python callbacks.
            for use_default in [false, true] {
                let dict = Dict::default();
                let first: PyObjectRef = vm.ctx.new_int(0).into();
                let key = CountedKey {
                    key: vm.ctx.new_int(hash::MODULUS).into(),
                    comparisons: core::cell::Cell::new(0),
                    preparations: core::cell::Cell::new(0),
                };
                let hash = hash_key(vm, &key);
                assert_eq!(hash_key(vm, &*first), hash);
                dict.insert(vm, &*first, hash, 1).unwrap();
                if use_default {
                    assert_eq!(dict.setdefault(vm, &key, hash, || 2).unwrap(), 2);
                } else {
                    dict.insert(vm, &key, hash, 2).unwrap();
                }
                assert_eq!(key.comparisons.get(), 1);
                assert_eq!(key.preparations.get(), 1);
                assert_eq!(dict.len(), 2);
                assert_table_invariants(&dict);
            }
        });
    }

    #[test]
    fn insertion_preparation_revalidates_same_size_vacancy() {
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let dict = Dict::default();
            let initial_buckets = dict.read().indices.len();
            let hash = hash_key(vm, &8usize);
            let calls = core::cell::Cell::new(0);
            // A winner occupies the saved terminal FREE without resizing.
            assert_eq!(
                dict.setdefault(vm, &8usize, hash, || {
                    calls.set(calls.get() + 1);
                    dict.insert(vm, &8usize, hash, 77).unwrap();
                    99
                })
                .unwrap(),
                77
            );
            assert_eq!(calls.get(), 1);
            assert_eq!(dict.len(), 1);
            assert_eq!(dict.read().indices.len(), initial_buckets);
            assert_table_invariants(&dict);

            let dict = Dict::default();
            dict.insert(vm, &0usize, hash_key(vm, &0usize), 0).unwrap();
            dict.delete(vm, &0usize, hash_key(vm, &0usize)).unwrap();
            assert_eq!(dict.read().indices[0], IndexEntry::DUMMY);
            // Preparation consumes the saved first DUMMY, but not the terminal
            // FREE at bucket 1. Both keys must survive the resulting re-probe.
            assert_eq!(
                dict.setdefault(vm, &8usize, hash, || {
                    dict.insert(vm, &16usize, hash_key(vm, &16usize), 16)
                        .unwrap();
                    8
                })
                .unwrap(),
                8
            );
            assert_eq!(dict.read().indices.len(), initial_buckets);
            assert_eq!(
                dict.get(vm, &16usize, hash_key(vm, &16usize)).unwrap(),
                Some(16)
            );
            assert_eq!(dict.get(vm, &8usize, hash).unwrap(), Some(8));
            assert_eq!(dict.len(), 2);
            assert_table_invariants(&dict);
        });
    }

    #[test]
    fn move_to_end_preserves_values_and_invalidates_layout() {
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let dict = Dict::default();
            let keys = [
                vm.ctx.intern_str("first"),
                vm.ctx.intern_str("middle"),
                vm.ctx.intern_str("last"),
            ];
            for (value, key) in keys.iter().enumerate() {
                dict.insert(vm, *key, hash_key(vm, *key), value).unwrap();
            }
            let hint = dict
                .hint_for_key(vm, keys[1], hash_key(vm, keys[1]))
                .unwrap()
                .unwrap() as usize;
            let version = dict.assign_keys_version();
            let size = dict.size();
            assert_ne!(version, 0);
            assert_eq!(
                dict.move_to_end(vm, keys[1], hash_key(vm, keys[1]))
                    .unwrap(),
                Some(1)
            );
            assert_eq!(dict.values(), vec![0, 2, 1]);
            assert_eq!(dict.keys_version(), 0);
            assert_eq!(dict.get_index_if_keys_version(version, hint), None);
            assert_eq!(dict.get_hint(keys[1], hint), None);
            assert!(dict.next_entry_checked(0, &size, |_, v| *v).is_err());
            assert!(
                dict.prev_entry_checked(size.entries_size - 1, &size, |_, v| *v)
                    .is_err()
            );

            let version = dict.assign_keys_version();
            let size = dict.size();
            assert_eq!(
                dict.move_to_end(vm, keys[1], hash_key(vm, keys[1]))
                    .unwrap(),
                Some(1)
            );
            assert_eq!(dict.keys_version(), version);
            assert_eq!(dict.size(), size);
            assert_eq!(
                dict.move_to_end(vm, "absent", hash_key(vm, "absent"))
                    .unwrap(),
                None
            );
            assert_eq!(dict.keys_version(), version);
            assert_eq!(dict.size(), size);
            assert_eq!(dict.values(), vec![0, 2, 1]);
        });
    }

    #[test]
    fn move_to_end_compacts_and_keeps_indices_consistent() {
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            for count in [2, 3, 32] {
                let dict = Dict::default();
                for key in 0..count {
                    dict.insert(vm, &key, hash_key(vm, &key), key).unwrap();
                }
                for step in 0..1024 {
                    let key = step % count;
                    let size = dict.size();
                    let hint = dict
                        .hint_for_key(vm, &key, hash_key(vm, &key))
                        .unwrap()
                        .unwrap() as usize;
                    let version = dict.assign_keys_version();
                    assert_eq!(
                        dict.move_to_end(vm, &key, hash_key(vm, &key)).unwrap(),
                        Some(key)
                    );
                    assert_eq!(dict.get_index_if_keys_version(version, hint), None);
                    assert!(dict.next_entry_checked(0, &size, |_, v| *v).is_err());
                    assert!(
                        dict.prev_entry_checked(size.entries_size - 1, &size, |_, v| *v)
                            .is_err()
                    );
                    let inner = dict.read();
                    assert_eq!(inner.used, count);
                    assert_eq!(inner.filled, count);
                    assert!(inner.entries.len() < 2 * count);
                    assert!(inner.entries.capacity() <= 4 * count);
                    let values: Vec<_> = inner.entries.iter().flatten().map(|e| e.value).collect();
                    assert_eq!(
                        values,
                        (1..=count).map(|i| (key + i) % count).collect::<Vec<_>>()
                    );
                    for (index, entry) in inner.entries.iter().enumerate() {
                        if let Some(entry) = entry {
                            assert_eq!(inner.indices[entry.index].index(), Some(index));
                            assert_eq!(entry.hash, entry.value.key_hash(vm).unwrap());
                        }
                    }
                    for (bucket, index) in inner.indices.iter().enumerate() {
                        if let Some(index) = index.index() {
                            assert_eq!(inner.entries[index].as_ref().unwrap().index, bucket);
                        }
                    }
                }
            }
        });
    }

    #[test]
    fn reinserting_deleted_key_compacts_entries() {
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            for count in [1, 5, 32] {
                let dict = Dict::default();
                for key in 0..count {
                    dict.insert(vm, &key, hash_key(vm, &key), key).unwrap();
                }
                let buckets = dict.read().indices.len();
                // The last key keeps reusing its own DUMMY index.
                let key = count - 1;
                for _ in 0..1024 {
                    dict.delete(vm, &key, hash_key(vm, &key)).unwrap();
                    dict.insert(vm, &key, hash_key(vm, &key), key).unwrap();
                    assert_table_invariants(&dict);
                    let inner = dict.read();
                    assert!(inner.entries.len() <= inner.indices.len() * 2 / 3);
                    assert!(inner.indices.len() <= buckets * 2);
                }
                assert_eq!(dict.values(), (0..count).collect::<Vec<_>>());
            }
        });
    }

    #[test]
    fn move_to_end_restores_only_matching_shared_shapes() {
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let first = vm.ctx.intern_str("move_first");
            let last = vm.ctx.intern_str("move_last");
            let dict = Dict::default();
            let peer = Dict::default();
            for table in [&dict, &peer] {
                table.insert(vm, first, hash_key(vm, first), 1).unwrap();
                table.insert(vm, last, hash_key(vm, last), 2).unwrap();
            }
            let version = dict.assign_keys_version();
            assert_eq!(peer.assign_keys_version(), version);
            dict.move_to_end(vm, first, hash_key(vm, first)).unwrap();
            assert_ne!(dict.assign_keys_version(), version);
            dict.move_to_end(vm, last, hash_key(vm, last)).unwrap();
            // The second move compacts back to the original hole-free layout.
            assert_eq!(dict.assign_keys_version(), version);
            assert_eq!(dict.get_index_if_keys_version(version, 0), Some(1));
            assert_eq!(dict.get_index_if_keys_version(version, 1), Some(2));
        });
    }

    #[test]
    fn fallible_snapshots_preserve_live_entry_order() {
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let dict = Dict::default();
            for key in 0..16usize {
                dict.insert(vm, &key, hash_key(vm, &key), key * 10).unwrap();
            }
            let deleted = 5usize;
            dict.delete(vm, &deleted, hash_key(vm, &deleted)).unwrap();
            dict.insert(vm, &deleted, hash_key(vm, &deleted), 77)
                .unwrap();
            let keys = dict.try_keys().unwrap();
            let values = dict.try_values().unwrap();
            let items = dict.try_items().unwrap();
            assert_eq!(keys.len(), 16);
            assert_eq!(items.len(), 16);
            assert_eq!(
                values,
                (0..16)
                    .filter(|i| *i != deleted)
                    .map(|i| i * 10)
                    .chain([77])
                    .collect::<Vec<_>>()
            );
            for ((k, v), (expected_key, expected_value)) in
                items.iter().zip(keys.iter().zip(values))
            {
                assert!(k.is(expected_key));
                assert_eq!(*v, expected_value);
            }
        });
    }

    #[test]
    fn clone_compacts_deleted_entries() {
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let dict = Dict::default();
            for key in 0..128usize {
                dict.insert(vm, &key, hash_key(vm, &key), key).unwrap();
            }
            for key in 0..120usize {
                dict.delete(vm, &key, hash_key(vm, &key)).unwrap();
            }
            let version = dict.assign_keys_version();
            let copied = dict.clone();
            assert_eq!(copied.keys_version(), 0);
            assert_eq!(dict.keys_version(), version);
            {
                let source = dict.read();
                let result = copied.read();
                assert_eq!(source.entries.len(), 128);
                assert_eq!(result.entries.len(), result.used);
                assert!(result.indices.len() < source.indices.len());
                assert!(result.entries.capacity() < source.entries.capacity());
                assert_eq!(result.filled, result.used);
            }
            assert_eq!(copied.values(), (120..128).collect::<Vec<_>>());
            for key in 120..128usize {
                assert_eq!(copied.get(vm, &key, hash_key(vm, &key)).unwrap(), Some(key));
            }
            copied
                .insert(vm, &0usize, hash_key(vm, &0usize), 0)
                .unwrap();
            assert!(!dict.contains(vm, &0usize, hash_key(vm, &0usize)).unwrap());
        });
    }

    #[test]
    fn clone_shrinks_indices_after_pop_back() {
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let dict = Dict::default();
            for key in 0..128usize {
                dict.insert(vm, &key, hash_key(vm, &key), ()).unwrap();
            }
            for _ in 0..124 {
                dict.pop_back().unwrap();
            }
            let copied = dict.clone();
            assert_eq!(copied.len(), 4);
            assert!(copied.read().indices.len() < dict.read().indices.len());
            for key in 0..4usize {
                assert!(copied.contains(vm, &key, hash_key(vm, &key)).unwrap());
                dict.delete(vm, &key, hash_key(vm, &key)).unwrap();
            }
            let empty = dict.clone();
            assert_eq!(dict.len(), 0);
            assert_eq!(empty.len(), 0);
            assert_eq!(
                empty.read().indices.len(),
                Dict::<()>::default().read().indices.len()
            );
            assert_eq!(empty.read().entries.capacity(), 0);
        });
    }

    #[test]
    fn module_attr_cache_rejects_mixed_entries_and_unsafe_layouts() {
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let name = vm.ctx.intern_str("target");
            let padding = vm.ctx.intern_str("padding");
            let first: Dict<i32> = Dict::default();
            let second: Dict<i32> = Dict::default();
            first.insert(vm, name, hash_key(vm, name), 10).unwrap();
            first
                .insert(vm, padding, hash_key(vm, padding), 20)
                .unwrap();
            second
                .insert(vm, padding, hash_key(vm, padding), 30)
                .unwrap();
            second.insert(vm, name, hash_key(vm, name), 40).unwrap();
            let (first_version, first_index) = first.module_attr_cache(name, vm).unwrap();
            let (second_version, second_index) = second.module_attr_cache(name, vm).unwrap();
            assert_ne!(first_version, second_version);
            assert_ne!(first_index, second_index);
            assert_eq!(
                first.get_cached_module_attr(name, first_version as usize, first_index.into(), vm),
                Some(10)
            );
            // These pairs model cache fields published by different writers.
            assert_eq!(
                first.get_cached_module_attr(name, first_version as usize, second_index.into(), vm),
                None
            );
            assert_eq!(
                second.get_cached_module_attr(
                    name,
                    second_version as usize,
                    first_index.into(),
                    vm
                ),
                None
            );

            let foreign_key: PyObjectRef = vm.ctx.new_int(7).into();
            first
                .insert(vm, &*foreign_key, hash_key(vm, &*foreign_key), 50)
                .unwrap();
            assert!(first.module_attr_cache(name, vm).is_none());
            assert_eq!(
                first.get_cached_module_attr(name, first_version as usize, first_index.into(), vm),
                None
            );
            first
                .delete(vm, &*foreign_key, hash_key(vm, &*foreign_key))
                .unwrap();
            first
                .insert(
                    vm,
                    vm.ctx.intern_str("__getattr__"),
                    hash_key(vm, vm.ctx.intern_str("__getattr__")),
                    60,
                )
                .unwrap();
            assert!(first.module_attr_cache(name, vm).is_none());

            let noninterned: Dict<i32> = Dict::default();
            noninterned
                .insert(
                    vm,
                    &*vm.ctx.new_str("target"),
                    hash_key(vm, &*vm.ctx.new_str("target")),
                    70,
                )
                .unwrap();
            let (version, index) = noninterned.module_attr_cache(name, vm).unwrap();
            assert_eq!(
                noninterned.get_cached_module_attr(name, version as usize, index.into(), vm),
                Some(70)
            );
        });
    }

    #[test]
    fn insert_basic() {
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let dict = Dict::default();
            assert_eq!(0, dict.len());

            let key1 = vm.new_pyobj(true);
            let value1 = vm.new_pyobj(ascii!("abc"));
            dict.insert(vm, &*key1, hash_key(vm, &*key1), value1)
                .unwrap();
            assert_eq!(1, dict.len());

            let key2 = vm.new_pyobj(ascii!("x"));
            let value2 = vm.new_pyobj(ascii!("def"));
            dict.insert(vm, &*key2, hash_key(vm, &*key2), value2.clone())
                .unwrap();
            assert_eq!(2, dict.len());

            dict.insert(vm, &*key1, hash_key(vm, &*key1), value2.clone())
                .unwrap();
            assert_eq!(2, dict.len());

            dict.delete(vm, &*key1, hash_key(vm, &*key1)).unwrap();
            assert_eq!(1, dict.len());

            dict.insert(vm, &*key1, hash_key(vm, &*key1), value2.clone())
                .unwrap();
            assert_eq!(2, dict.len());

            assert!(dict.contains(vm, &*key1, hash_key(vm, &*key1)).unwrap());
            assert!(dict.contains(vm, "x", hash_key(vm, "x")).unwrap());

            let val = dict.get(vm, "x", hash_key(vm, "x")).unwrap().unwrap();
            vm.bool_eq(&val, &value2)
                .expect("retrieved value must be equal to inserted value.");
        })
    }

    #[test]
    fn reserve_empty_avoids_growth() {
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let dict = Dict::default();
            dict.reserve_for_empty(usize::MAX);
            assert_eq!(dict.read().indices.len(), 8);
            assert_eq!(dict.read().entries.capacity(), 0);

            let version = dict.assign_keys_version();
            let count = 1000;
            dict.reserve_for_empty(count);
            assert_eq!(dict.keys_version(), version);
            let capacity = {
                let inner = dict.read();
                (inner.indices.len(), inner.entries.capacity())
            };
            for key in 0..count {
                dict.insert(vm, &key, hash_key(vm, &key), vm.ctx.none())
                    .unwrap();
                let inner = dict.read();
                assert_eq!((inner.indices.len(), inner.entries.capacity()), capacity);
            }
            assert_eq!(dict.len(), count);
            assert!(
                dict.contains(vm, &(count - 1), hash_key(vm, &(count - 1)))
                    .unwrap()
            );

            // Existing and tombstoned layouts are left intact.
            dict.reserve_for_empty(count * 4);
            {
                let inner = dict.read();
                assert_eq!((inner.indices.len(), inner.entries.capacity()), capacity);
            }
            for key in 0..count {
                dict.delete(vm, &key, hash_key(vm, &key)).unwrap();
            }
            let old_size = dict.read().size();
            dict.reserve_for_empty(count * 4);
            assert_eq!(dict.read().size(), old_size);
        })
    }

    macro_rules! hash_tests {
        ($($name:ident: $example_hash:expr,)*) => {
            $(
                #[test]
                fn $name() {
                    check_hash_equivalence($example_hash);
                }
            )*
        }
    }

    hash_tests! {
        abc: "abc",
        x: "x",
    }

    fn check_hash_equivalence(text: &str) {
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let value1 = text;
            let value2 = vm.new_pyobj(value1.to_owned());

            let hash1 = value1.key_hash(vm).expect("Hash should not fail.");
            let hash2 = value2.key_hash(vm).expect("Hash should not fail.");
            assert_eq!(hash1, hash2);
        })
    }

    #[test]
    fn clone_into_empty_copies_only_into_an_empty_dict() {
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let fill = |keys: core::ops::Range<usize>| {
                let dict = Dict::default();
                for key in keys {
                    dict.insert(vm, &key, hash_key(vm, &key), key).unwrap();
                }
                dict
            };
            let source = fill(0..100);
            let target = fill(200..201);
            let version = target.assign_keys_version();
            assert_ne!(version, 0);
            assert!(!target.clone_into_empty(&source));

            target
                .delete(vm, &200usize, hash_key(vm, &200usize))
                .unwrap();
            assert!(target.clone_into_empty(&source));
            assert_ne!(target.keys_version(), version);
            for key in 0..101usize {
                let hash = hash_key(vm, &key);
                assert_eq!(
                    target.get(vm, &key, hash).unwrap(),
                    source.get(vm, &key, hash).unwrap()
                );
            }

            // A source with a hole is merged key by key instead.
            source.delete(vm, &50usize, hash_key(vm, &50usize)).unwrap();
            assert!(!fill(0..0).clone_into_empty(&source));
        });
    }

    #[test]
    fn replace_contents_invalidates_cached_indices() {
        Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let dict = Dict::default();
            dict.insert(vm, &1usize, hash_key(vm, &1usize), ()).unwrap();
            let old_version = dict.assign_keys_version();
            assert_ne!(old_version, 0);

            let replacement = Dict::default();
            replacement
                .insert(vm, &2usize, hash_key(vm, &2usize), ())
                .unwrap();
            assert_ne!(replacement.assign_keys_version(), 0);
            dict.replace_contents(replacement);

            assert_eq!(dict.keys_version(), 0);
            assert_eq!(dict.get_index_if_keys_version(old_version, 0), None);
            assert!(!dict.contains(vm, &1usize, hash_key(vm, &1usize)).unwrap());
            assert!(dict.contains(vm, &2usize, hash_key(vm, &2usize)).unwrap());
        });
    }
}
