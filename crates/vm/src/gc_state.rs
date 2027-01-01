//! Garbage Collection State and Algorithm
//!
//! Generational garbage collection using an intrusive doubly-linked list.

use crate::builtins::{PyListRef, PyTuple};
use crate::class::StaticType;
use crate::common::linked_list::LinkedList;
use crate::common::lock::{OnceCell, PyMutex, PyRwLock};
use crate::object::{GC_NO_OWNER, GC_PERMANENT, GC_REACHABLE, GC_UNTRACKED, GcLink, GcOwner};
#[cfg(feature = "threading")]
use crate::protocol::PyBuffer;
use crate::vm::InterpreterCells;
#[cfg(feature = "threading")]
use crate::vm::stop_the_world::StopTheWorldGroup;
use crate::{AsObject, PyObject, PyObjectRef};
use core::ptr::NonNull;
#[cfg(feature = "threading")]
use core::sync::atomic::AtomicU8;
use core::sync::atomic::{
    AtomicBool, AtomicI32, AtomicPtr, AtomicU16, AtomicU32, AtomicUsize, Ordering,
};

fn elapsed_secs(
    #[cfg(target_arch = "wasm32")] _start: (),
    #[cfg(not(target_arch = "wasm32"))] start: std::time::Instant,
) -> f64 {
    cfg_select! {
        target_arch = "wasm32" => 0.0,
        _ => start.elapsed().as_secs_f64(),
    }
}

/// Write a line to the current interpreter's stderr. This can allocate and run
/// Python, so never call it with a list lock held or the world stopped.
fn write_gc_debug(args: core::fmt::Arguments<'_>) {
    if crate::vm::thread::current_vm_is_set() {
        crate::vm::thread::with_current_vm(|vm| vm.write_stderr_fmt(format_args!("{args}\n")));
    } else {
        #[cfg(not(native_host_io))]
        eprintln!("{args}");
    }
}

bitflags::bitflags! {
    /// GC debug flags (see Include/internal/pycore_gc.h)
    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
    pub struct GcDebugFlags: u32 {
        /// Print collection statistics
        const STATS         = 1 << 0;
        /// Print collectable objects
        const COLLECTABLE   = 1 << 1;
        /// Print uncollectable objects
        const UNCOLLECTABLE = 1 << 2;
        /// Save all garbage in gc.garbage
        const SAVEALL       = 1 << 5;
        /// DEBUG_COLLECTABLE | DEBUG_UNCOLLECTABLE | DEBUG_SAVEALL
        const LEAK = Self::COLLECTABLE.bits() | Self::UNCOLLECTABLE.bits() | Self::SAVEALL.bits();
    }
}

/// Result from a single collection run
#[derive(Clone, Copy, Debug, Default)]
pub struct CollectResult {
    pub collected: usize,
    pub uncollectable: usize,
    pub candidates: usize,
    pub duration: f64,
}

/// Statistics for a single generation (gc_generation_stats)
#[derive(Clone, Copy, Debug, Default)]
pub struct GcStats {
    pub collections: usize,
    pub collected: usize,
    pub uncollectable: usize,
    pub candidates: usize,
    pub duration: f64,
}

/// One generation's collection policy and statistics, per interpreter.
///
/// The objects themselves, and so the occupancy count, are on [`GcLists`].
pub struct GcGeneration {
    /// Threshold for triggering collection
    threshold: AtomicI32,
    /// Collection statistics
    stats: PyMutex<GcStats>,
}

impl GcGeneration {
    #[must_use]
    pub const fn new(threshold: i32) -> Self {
        Self {
            threshold: AtomicI32::new(threshold),
            stats: PyMutex::new(GcStats {
                collections: 0,
                collected: 0,
                uncollectable: 0,
                candidates: 0,
                duration: 0.0,
            }),
        }
    }

    /// Relaxed: this is policy read once per allocation, and a collection
    /// racing `gc.set_threshold()` may use either value.
    pub fn threshold(&self) -> i32 {
        self.threshold.load(Ordering::Relaxed)
    }

    pub fn set_threshold(&self, value: i32) {
        self.threshold.store(value, Ordering::Relaxed);
    }

    pub fn stats(&self) -> GcStats {
        let guard = self.stats.lock();
        GcStats {
            collections: guard.collections,
            collected: guard.collected,
            uncollectable: guard.uncollectable,
            candidates: guard.candidates,
            duration: guard.duration,
        }
    }

    pub fn update_stats(
        &self,
        collected: usize,
        uncollectable: usize,
        candidates: usize,
        duration: f64,
    ) {
        let mut guard = self.stats.lock();
        guard.collections += 1;
        guard.collected += collected;
        guard.uncollectable += uncollectable;
        guard.candidates += candidates;
        guard.duration += duration;
    }

    /// Reset the stats mutex to unlocked state after fork().
    ///
    /// # Safety
    /// Must only be called after fork() in the child process when no other
    /// threads exist.
    #[cfg(all(unix, feature = "threading", feature = "fork"))]
    unsafe fn reinit_stats_after_fork(&self) {
        unsafe { crate::common::lock::reinit_mutex_after_fork(&self.stats) };
    }
}

/// Drop one from a generation's occupancy.
///
/// A collection resets the counts of the generations it emptied after the world
/// has restarted, so an object tracked in between is on its list with the count
/// already zeroed, and untracking it must not wrap.
fn release_count(count: &AtomicUsize) {
    let _ = count.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
}

/// Wrapper for NonNull<PyObject> to impl Hash/Eq for use in temporary collection sets.
/// Only used within collect_inner, never shared across threads.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct GcPtr(NonNull<PyObject>);

/// Hashing for the tables a collection keys by an object's address.
///
/// The default hasher is SipHash, which buys resistance against a caller
/// choosing keys that collide. Nothing chooses these keys: they are addresses
/// this process handed out, and the tables live and die inside one collection.
/// What a collection needs from them is speed -- it hashes every tracked
/// object -- so this runs the address through a handful of multiplies and
/// shifts instead. The shifts are what earns the speed: a table picks its
/// bucket from the low bits, and an address arrives with its low bits zeroed
/// by alignment, so entropy has to be carried downward or every object lands
/// in the same few buckets.
#[derive(Default)]
struct GcPtrHasher(u64);

impl core::hash::Hasher for GcPtrHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write_usize(&mut self, value: usize) {
        let mut z = (value as u64).wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        self.0 = z ^ (z >> 31);
    }

    fn write(&mut self, bytes: &[u8]) {
        // Addresses reach this hasher through `write_usize`; a key hashed any
        // other way still has to land somewhere sensible.
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01B3);
        }
    }
}

type GcBuildHasher = core::hash::BuildHasherDefault<GcPtrHasher>;
type GcSet<T> = std::collections::HashSet<T, GcBuildHasher>;
type GcMap<K, V> = std::collections::HashMap<K, V, GcBuildHasher>;

/// The lists of the objects one interpreter tracks, which are the only ones its
/// collections walk.
///
/// Being on one of these lists is what makes an object the interpreter's. An
/// object is untracked from `default_dealloc`, where no interpreter is in
/// scope, so its header names the lists it is on: `gc_owner` is their tag and
/// [`GcListsTable`] maps that back to them.
///
/// The lists and their tag are never freed. [`GcInterpreterState`] holds them
/// from its creation to its drop, which empties them and hands them to a later
/// interpreter, so a thread that looked them up just before that still has
/// valid locks to take.
// Interpreters allocate in parallel, each writing to its own lists only.
#[repr(align(128))]
pub(crate) struct GcLists {
    /// Per-generation intrusive linked lists for object tracking.
    /// Objects start in gen0, survivors are promoted to gen1, then gen2.
    generation_lists: [PyRwLock<LinkedList<GcLink>>; 3],
    /// Frozen/permanent objects (excluded from normal GC)
    permanent_list: PyRwLock<LinkedList<GcLink>>,
    /// Number of tracked objects per generation.
    ///
    /// Advisory: they drive the collection threshold and `gc.get_count()`, and
    /// the generation locks — not these counters — order the list changes they
    /// describe. Every access is therefore relaxed, which keeps the tracking and
    /// untracking of every object off the barrier path.
    counts: [AtomicUsize; 3],
    /// Number of frozen objects. Advisory, like `counts`.
    permanent_count: AtomicUsize,
    /// Mutex for collection (prevents concurrent collections of these lists)
    collecting: PyMutex<()>,
    /// `gc_owner` of the objects on these lists. Never changes.
    owner: GcOwner,
    /// While no interpreter holds these lists: the tag of the next free ones,
    /// or `GC_NO_OWNER`.
    next_free: AtomicU16,
}

// SAFETY: All fields are either inherently Send/Sync (atomics, RwLock, Mutex) or protected by PyMutex.
// LinkedList<GcLink> is Send+Sync because GcLink's Target (PyObject) is Send+Sync.
#[cfg(feature = "threading")]
unsafe impl Send for GcLists {}
#[cfg(feature = "threading")]
unsafe impl Sync for GcLists {}

/// Bucket `i` of a [`GcListsTable`] holds the lists of tags `2^i..2^(i+1)`.
const GC_LISTS_BUCKETS: usize = GcOwner::BITS as usize;

/// Every [`GcLists`] ever allocated, indexed by tag.
///
/// Append-only segmented table: finding the lists of a tag is one atomic load.
/// A missing bucket is allocated under `alloc_lock`, and none is ever moved or
/// freed. Lists given back are reused before new ones are taken, so the table
/// grows with the number of interpreters alive at once.
///
/// `alloc_lock` orders the changes, but each of them also takes effect in a
/// single store. A thread creating or dropping an interpreter is not one that
/// fork waits for, and where it was cut off the child finds either the state
/// before or the state after.
struct GcListsTable {
    buckets: [AtomicPtr<GcLists>; GC_LISTS_BUCKETS],
    alloc_lock: PyMutex<()>,
    /// Highest tag handed out so far.
    last_owner: AtomicU16,
    /// Tag of the first free lists, or `GC_NO_OWNER`.
    first_free: AtomicU16,
}

impl GcListsTable {
    const fn new() -> Self {
        Self {
            buckets: [const { AtomicPtr::new(core::ptr::null_mut()) }; GC_LISTS_BUCKETS],
            alloc_lock: PyMutex::new(()),
            last_owner: AtomicU16::new(GC_NO_OWNER),
            first_free: AtomicU16::new(GC_NO_OWNER),
        }
    }

    const fn position(owner: GcOwner) -> (usize, usize) {
        debug_assert!(owner != GC_NO_OWNER);
        let bucket = (GcOwner::BITS - 1 - owner.leading_zeros()) as usize;
        (bucket, owner as usize - (1 << bucket))
    }

    /// The lists tagged `owner`, which must have been handed out.
    #[inline]
    fn get(&self, owner: GcOwner) -> &'static GcLists {
        let (bucket, offset) = Self::position(owner);
        let ptr = self.buckets[bucket].load(Ordering::Acquire);
        debug_assert!(!ptr.is_null(), "gc_owner {owner} was never handed out");
        // SAFETY: the bucket was allocated before the tag was handed out, and
        // is never freed.
        unsafe { &*ptr.add(offset) }
    }

    /// Take lists that no interpreter holds. They are empty.
    ///
    /// # Panics
    /// When every tag belongs to an interpreter that still exists. Sharing the
    /// tag of one would mix up their objects, so there is nothing to fall back
    /// to.
    fn acquire(&self) -> &'static GcLists {
        let _guard = self.alloc_lock.lock();
        let free = self.first_free.load(Ordering::Relaxed);
        if free != GC_NO_OWNER {
            let lists = self.get(free);
            self.first_free
                .store(lists.next_free.load(Ordering::Relaxed), Ordering::Release);
            debug_assert!(lists.is_empty(), "an object was tracked on free lists");
            return lists;
        }

        let owner = self
            .last_owner
            .load(Ordering::Relaxed)
            .checked_add(1)
            .expect("too many interpreters are alive");
        let (bucket, _) = Self::position(owner);
        if self.buckets[bucket].load(Ordering::Relaxed).is_null() {
            let first = 1usize << bucket;
            let lists: Box<[GcLists]> = (first..2 * first)
                .map(|owner| GcLists::new(owner as GcOwner))
                .collect();
            let ptr = Box::into_raw(lists).cast::<GcLists>();
            self.buckets[bucket].store(ptr, Ordering::Release);
        }
        self.last_owner.store(owner, Ordering::Release);
        self.get(owner)
    }

    /// Give back the lists of an interpreter that is gone, after
    /// [`GcLists::untrack_all`] emptied them.
    fn release(&self, lists: &'static GcLists) {
        let _guard = self.alloc_lock.lock();
        lists
            .next_free
            .store(self.first_free.load(Ordering::Relaxed), Ordering::Relaxed);
        self.first_free.store(lists.owner, Ordering::Release);
    }

    /// Make the table usable in a fork child.
    ///
    /// Resets the locks of all lists, not only of those an interpreter holds:
    /// a thread that is gone may have been emptying some, or untracking an
    /// object that outlived its interpreter.
    ///
    /// # Safety
    /// Must only be called after fork() in the child process when no other
    /// threads exist. The calling thread must NOT hold any of these locks.
    #[cfg(all(unix, feature = "threading", feature = "fork"))]
    unsafe fn reinit_after_fork(&self) {
        unsafe {
            crate::common::lock::reinit_mutex_after_fork(&self.alloc_lock);
            for owner in 1..=self.last_owner.load(Ordering::Acquire) {
                self.get(owner).reinit_after_fork();
            }
        }
    }
}

/// In threading mode this is a true global (OnceLock).
/// In non-threading mode this is thread-local, because PyRwLock/PyMutex
/// use Cell-based locks that are not Sync.
fn gc_lists_table() -> &'static GcListsTable {
    rustpython_common::static_cell! {
        static GC_LISTS_TABLE: GcListsTable;
    }
    GC_LISTS_TABLE.get_or_init(GcListsTable::new)
}

/// Reset the locks of every interpreter's lists, and of the lists no
/// interpreter holds, after fork().
///
/// # Safety
/// Must only be called after fork() in the child process when no other
/// threads exist. The calling thread must NOT hold any of these locks.
#[cfg(all(unix, feature = "threading", feature = "fork"))]
pub(crate) unsafe fn reinit_lists_after_fork() {
    unsafe { gc_lists_table().reinit_after_fork() };
}

impl GcLists {
    const fn new(owner: GcOwner) -> Self {
        Self {
            generation_lists: [
                PyRwLock::new(LinkedList::new()),
                PyRwLock::new(LinkedList::new()),
                PyRwLock::new(LinkedList::new()),
            ],
            permanent_list: PyRwLock::new(LinkedList::new()),
            counts: [
                AtomicUsize::new(0),
                AtomicUsize::new(0),
                AtomicUsize::new(0),
            ],
            permanent_count: AtomicUsize::new(0),
            collecting: PyMutex::new(()),
            owner,
            next_free: AtomicU16::new(GC_NO_OWNER),
        }
    }

    /// Get counts for all generations.
    fn get_count(&self) -> (usize, usize, usize) {
        (
            self.counts[0].load(Ordering::Relaxed),
            self.counts[1].load(Ordering::Relaxed),
            self.counts[2].load(Ordering::Relaxed),
        )
    }

    /// Track a new object (add to gen0).
    /// O(1) — intrusive linked list push_front, no hashing.
    ///
    /// # Safety
    /// obj must be a valid pointer to an untracked PyObject, and the
    /// interpreter that holds these lists must be running.
    unsafe fn track_object(&self, obj: NonNull<PyObject>) {
        let obj_ref = unsafe { obj.as_ref() };
        obj_ref.set_gc_tracked();
        obj_ref.set_gc_owner(self.owner);
        obj_ref.set_gc_generation(0);

        self.generation_lists[0].write().push_front(obj);
        self.counts[0].fetch_add(1, Ordering::Relaxed);
    }

    /// Track a freshly allocated object (add to gen0).
    ///
    /// Like [`Self::track_object`], but for the hot allocation path only:
    /// `obj`'s `gc_bits` must still hold its freshly-initialized value of `0`
    /// (true right after `Py::new` or a freelist pop, both of which zero
    /// it), so the tracked bit can go in with a plain store instead of the
    /// `fetch_or` `set_gc_tracked()` needs to be safe for the general case
    /// (e.g. re-tracking a resurrected object, whose bits are not zero — it
    /// may carry `FINALIZED`). A plain relaxed store compiles to a single
    /// store instruction; `fetch_or` is a read-modify-write that, even
    /// without contention, is measurably pricier on a hot per-allocation path.
    ///
    /// # Safety
    /// obj must be a valid pointer to a PyObject whose `gc_bits` is still `0`.
    unsafe fn track_object_fresh(&self, obj: NonNull<PyObject>) {
        let obj_ref = unsafe { obj.as_ref() };
        obj_ref.init_gc_tracked_bit();
        obj_ref.set_gc_owner(self.owner);
        obj_ref.set_gc_generation(0);

        self.generation_lists[0].write().push_front(obj);
        self.counts[0].fetch_add(1, Ordering::Relaxed);
    }

    /// Track two freshly allocated objects as one push under one list lock.
    ///
    /// Like [`Self::track_object_fresh`] twice over, for a pair that is always
    /// born together: a generator and the frame it owns. Doing it in one go
    /// saves the second lock round trip on a path that runs per generator.
    ///
    /// # Safety
    /// Both must be valid pointers to PyObjects whose `gc_bits` is still `0`.
    unsafe fn track_pair_fresh(&self, a: NonNull<PyObject>, b: NonNull<PyObject>) {
        debug_assert_ne!(a, b);
        for obj in [a, b] {
            let obj_ref = unsafe { obj.as_ref() };
            obj_ref.init_gc_tracked_bit();
            obj_ref.set_gc_owner(self.owner);
            obj_ref.set_gc_generation(0);
        }

        {
            let mut list = self.generation_lists[0].write();
            list.push_front(a);
            list.push_front(b);
        }
        self.counts[0].fetch_add(2, Ordering::Relaxed);
    }

    /// The list that holds these lists' objects of generation `generation`, and
    /// its occupancy. `None` for `GC_UNTRACKED`.
    fn list_of(&self, generation: u8) -> Option<(&PyRwLock<LinkedList<GcLink>>, &AtomicUsize)> {
        match generation {
            0..=2 => {
                let index = generation as usize;
                Some((&self.generation_lists[index], &self.counts[index]))
            }
            GC_PERMANENT => Some((&self.permanent_list, &self.permanent_count)),
            _ => None,
        }
    }

    /// Untrack every object, for an interpreter that is gone.
    ///
    /// The objects left outlived it, held by another interpreter or by a cycle
    /// that nothing will collect. They stay valid, and an interpreter that gets
    /// hold of one can track it again.
    ///
    /// The interpreter must not be running on any thread, so that nothing is
    /// tracked here meanwhile. Other threads may untrack.
    fn untrack_all(&self) {
        const BATCH: usize = 256;

        debug_assert!(!self.collecting.is_locked());
        let mut batch = Vec::new();
        for generation in [0, 1, 2, GC_PERMANENT] {
            let (list_lock, count) = self.list_of(generation).unwrap();
            loop {
                {
                    let mut list = list_lock.write();
                    while batch.len() < BATCH
                        && let Some(obj) = list.pop_front()
                    {
                        // SAFETY: an object is untracked under this lock before
                        // it is freed, and this one was still on the list.
                        let obj_ref = unsafe { obj.as_ref() };
                        if let Some(strong) = obj_ref.try_to_owned() {
                            // Deallocating reads the tracked bit without the
                            // lock. This reference is dropped after the last
                            // access here, which orders the two.
                            obj_ref.set_gc_generation(GC_UNTRACKED);
                            obj_ref.clear_gc_tracked();
                            batch.push(strong);
                        } else {
                            // Already being deallocated. The tracked bit stays,
                            // so that `untrack_object` still runs for it, and
                            // pairs with this store before the memory is freed.
                            obj_ref.set_gc_untracked_release();
                        }
                    }
                }
                if batch.is_empty() {
                    break;
                }
                // The last reference to an object may be the one held here, and
                // dropping it runs arbitrary code.
                batch.clear();
            }
            count.store(0, Ordering::Relaxed);
        }
    }

    fn is_empty(&self) -> bool {
        self.generation_lists
            .iter()
            .chain([&self.permanent_list])
            .all(|list| list.read().is_empty())
    }

    /// Get the tracked objects (for gc.get_objects).
    /// If generation is None, returns all of them.
    /// If generation is Some(n), returns those in generation n only.
    fn get_objects(&self, generation: Option<i32>, include_permanent: bool) -> Vec<PyObjectRef> {
        fn collect_from_list(list: &LinkedList<GcLink>) -> impl Iterator<Item = PyObjectRef> + '_ {
            list.iter().filter_map(|obj| obj.try_to_owned())
        }

        match generation {
            None => {
                // Return all tracked objects from all generations + permanent
                let mut result = Vec::new();
                for gen_list in &self.generation_lists {
                    result.extend(collect_from_list(&gen_list.read()));
                }
                if include_permanent {
                    result.extend(collect_from_list(&self.permanent_list.read()));
                }
                result
            }
            Some(g) if (0..=2).contains(&g) => {
                let guard = self.generation_lists[g as usize].read();
                collect_from_list(&guard).collect()
            }
            _ => Vec::new(),
        }
    }
}

impl GcInterpreterState {
    /// Check if automatic GC should run and run it if needed.
    /// Called after object allocation.
    /// Returns true if GC was run, false otherwise.
    fn maybe_collect(&self) -> bool {
        if !self.is_enabled() {
            return false;
        }

        // Check gen0 threshold
        let count0 = self.lists.counts[0].load(Ordering::Relaxed) as u32;
        let threshold0 = self.generations[0].threshold();
        if threshold0 != 0 && i64::from(count0) > i64::from(threshold0) {
            #[cfg(feature = "threading")]
            {
                // Defer to the next bytecode safepoint. Collecting here would
                // stop the world while this thread may hold an internal lock
                // (e.g. a lazily-initialized frame locals cell) that another
                // thread is blocked on with no way to reach a safepoint —
                // a deadlock. At a safepoint no such lock is held.
                if self.scheduled.load(Ordering::Relaxed) & COLLECT == 0 {
                    self.scheduled.fetch_or(COLLECT, Ordering::Relaxed);
                }
                return false;
            }
            // Without threading there is no safepoint to defer to and no other
            // thread whose frames could be read mid-mutation, so collect inline.
            #[cfg(not(feature = "threading"))]
            {
                self.collect_inner(0, false);
                return true;
            }
        }

        false
    }

    fn collect_inner(&self, generation: usize, force: bool) -> CollectResult {
        self.collect_with_callbacks(generation, force, None, || {}, |_| {})
    }

    fn collect_with_callbacks(
        &self,
        generation: usize,
        force: bool,
        last_cells: Option<&InterpreterCells>,
        before: impl FnOnce(),
        after: impl FnOnce(&CollectResult),
    ) -> CollectResult {
        if !force && !self.is_enabled() {
            #[cfg(feature = "threading")]
            self.scheduled.fetch_and(!COLLECT, Ordering::Relaxed);
            return CollectResult::default();
        }

        // Try to acquire the collecting lock
        let Some(_guard) = self.lists.collecting.try_lock() else {
            return CollectResult::default();
        };

        // A busy collector must not consume a request made since it started.
        // Clear only after acquiring the lock, before callbacks can request
        // a later collection.
        #[cfg(feature = "threading")]
        self.scheduled.fetch_and(!COLLECT, Ordering::Relaxed);

        before();
        // Drop the body's generation locks, STW guards and temporary roots
        // before Python callbacks run, but retain the collecting lock.
        let result = self.collect_locked(generation, last_cells);
        after(&result);
        result
    }

    /// Stop the other threads of the interpreter that is collecting.
    ///
    /// That is the current one, except for an embedder that collects through
    /// another interpreter's state. Nothing here says whose state that is, so
    /// every interpreter is stopped then.
    #[cfg(feature = "threading")]
    fn stop_the_world(&self) -> StopTheWorldGroup {
        let own = crate::vm::thread::try_with_current_vm(|vm| {
            core::ptr::eq(&vm.state.gc, self).then(|| vm.state.clone())
        });
        match own.flatten() {
            Some(state) => StopTheWorldGroup::one(state),
            None => StopTheWorldGroup::new(),
        }
    }

    /// `last_cells` are the cells of this interpreter in its last collection,
    /// which does not count them as roots.
    fn collect_locked(
        &self,
        generation: usize,
        last_cells: Option<&InterpreterCells>,
    ) -> CollectResult {
        let lists = self.lists;
        let start_time = cfg_select! {
            target_arch = "wasm32" => (),
            _ => std::time::Instant::now(),
        };

        // Memory barrier to ensure visibility of all reference count updates
        // from other threads before we start analyzing the object graph.
        core::sync::atomic::fence(Ordering::SeqCst);

        let generation = generation.min(2);
        let debug = self.get_debug();

        // Clear the method cache to release strong references that
        // might prevent cycle collection (_PyType_ClearCache).
        // Collection always runs on the current VM, which is this
        // interpreter's VM (`vm.state.gc.collect*`).
        crate::vm::thread::try_with_current_vm(|vm| {
            vm.state.types.cache.clear();
        });

        // Backstop for QSBR reclamation (threads may have missed requests).
        #[cfg(feature = "threading")]
        crate::object::qsbr::QSBR.process();

        // Stop the world before reading any tracked object's interpreter
        // state. Requested *before* the generation read locks are taken: a
        // thread parking at a safepoint may still hold a generation write lock
        // (track/untrack/promote) and must be able to release it to reach the
        // safepoint. It could not do so if this thread already held a read
        // lock it was waiting behind — hence the ordering.
        //
        // Auto-collection is deferred to a bytecode safepoint (see
        // `maybe_collect`), where no internal lock is held, so it never stops
        // the world under a lock. Explicit `gc.collect()` runs synchronously
        // here; a re-entrant call from a finalizer during an in-progress
        // collection is turned into a no-op by the `collecting` try_lock above.
        // The one residual is an explicit `gc.collect()` reached from a
        // finalizer/`__del__` that runs inline while a non-generation internal
        // lock is still held (e.g. a container write lock during element
        // replacement) with another thread blocked on that same lock: stopping
        // the world then waits for a thread that cannot reach a safepoint.
        // Closing it fully would require making those locks stop-the-world
        // aware; `STW_LOCK` only serializes the requesters.
        #[cfg(feature = "threading")]
        let mut stw = self.stop_the_world();

        // Step 1: Gather objects from generations 0..=generation
        // Hold read locks for the entire scan to prevent concurrent modifications.
        let gen_locks: Vec<_> = (0..=generation)
            .map(|i| lists.generation_lists[i].read())
            .collect();

        // Only this interpreter's objects are on its lists. Another
        // interpreter's stay out of the candidate set, so they act as external
        // roots: anything they reference survives this pass. That interpreter
        // may be collecting too, so `GcBits::COLLECTING` on a referent counts
        // only if this interpreter owns it.
        //
        // Each candidate carries its own count, with `GcBits::COLLECTING`
        // saying the count is there. Every edge in the heap is answered from
        // that bit and that field; a table keyed by address turned each of
        // those answers into a hash of the address instead. `candidate_ptrs`
        // keeps the candidates in a walkable order, and the bit is what keeps
        // an object that appears in two generation lists out of it twice.
        let mut candidate_ptrs: Vec<GcPtr> = Vec::new();
        // Exact atomic tuples cannot participate in cycles. Pin them until
        // their lists can be updated outside the generation read locks, and
        // do not drop these pins until the world has restarted.
        let mut atomic_tuples = Vec::new();
        for gen_list in &gen_locks {
            for obj in gen_list.iter() {
                debug_assert_eq!(
                    obj.gc_owner(),
                    lists.owner,
                    "candidate {obj:p} belongs to another interpreter"
                );
                let strong_count = obj.strong_count();
                if strong_count > 0 && !obj.is_gc_collecting() {
                    if obj.downcast_ref::<PyTuple>().is_some_and(|tuple| {
                        PyTuple::static_cell()
                            .get()
                            .is_some_and(|typ| tuple.class().is(typ))
                            && tuple
                                .as_slice()
                                .iter()
                                .all(|item| !item.gc_may_have_edges())
                    }) {
                        if let Some(tuple) = obj.try_to_owned() {
                            atomic_tuples.push(tuple);
                        }
                        continue;
                    }
                    obj.start_gc_refs(strong_count);
                    candidate_ptrs.push(GcPtr(NonNull::from(obj)));
                }
            }
        }

        // Written once the world has restarted.
        let mut untrack_failures = Vec::new();

        if candidate_ptrs.is_empty() {
            drop(gen_locks);
            for tuple in &atomic_tuples {
                // SAFETY: pinned exact tuples, with the world still stopped.
                untrack_failures
                    .extend(unsafe { try_untrack_object(NonNull::from(tuple.as_ref())) }.err());
            }
            #[cfg(feature = "threading")]
            stw.restart();
            untrack_failures.iter().for_each(UntrackFailure::write);
            drop(atomic_tuples);
            // Reset counts for generations whose objects were promoted away.
            // For gen2 (oldest), survivors stay in-place so don't reset gen2 count.
            let reset_end = if generation >= 2 { 2 } else { generation + 1 };
            for count in lists.counts.iter().take(reset_end) {
                count.store(0, Ordering::Relaxed);
            }

            let duration = elapsed_secs(start_time);

            self.generations[generation].update_stats(0, 0, 0, duration);
            return CollectResult {
                collected: 0,
                uncollectable: 0,
                candidates: 0,
                duration,
            };
        }

        let candidates = candidate_ptrs.len();

        // Step 3: Subtract internal references
        // Pre-compute referent pointers once per object so that both step 3
        // (subtract refs) and step 4 (BFS reachability) see the same snapshot
        // of each object's children. Without this, a dict whose write lock is
        // held during one traversal but not the other can yield inconsistent
        // results, causing live objects to be incorrectly collected.
        //
        // Every object's referents go in one buffer, with each object holding
        // the range that is its own: a vector each would be an allocation per
        // tracked object, and the collection wants them all at once anyway.
        let mut referent_ptrs: Vec<NonNull<PyObject>> = Vec::new();
        let mut referent_ranges: GcMap<GcPtr, (usize, usize)> = GcMap::default();

        let subtract_ref = |child: &PyObject| {
            if child.gc_owner() == lists.owner && child.is_gc_collecting() {
                child.subtract_gc_ref();
            }
        };
        if let Some(cells) = last_cells {
            cells.traverse(&mut |child| subtract_ref(child));
        }
        for &ptr in &candidate_ptrs {
            let obj = unsafe { ptr.0.as_ref() };
            if obj.strong_count() == 0 {
                continue;
            }
            let start = referent_ptrs.len();
            unsafe { obj.gc_extend_referent_ptrs(&mut referent_ptrs) };
            let end = referent_ptrs.len();
            for &child_ptr in &referent_ptrs[start..end] {
                // SAFETY: the referents came from `traverse`, which handed out
                // live references to them, and the world is stopped.
                subtract_ref(unsafe { child_ptr.as_ref() });
            }
            referent_ranges.insert(ptr, (start, end));
        }

        // Step 4: Find reachable objects (gc_refs > 0) and traverse from them
        let mut worklist: Vec<GcPtr> = Vec::new();

        for &ptr in &candidate_ptrs {
            let obj = unsafe { ptr.0.as_ref() };
            if obj.gc_refs() > 0 {
                obj.mark_gc_reachable();
                worklist.push(ptr);
            }
        }

        while let Some(ptr) = worklist.pop() {
            let obj = unsafe { ptr.0.as_ref() };
            if obj.is_gc_tracked() {
                // Reuse the pre-computed referent pointers from step 3, in
                // place: copying them out again costs a second pass over every
                // edge in the heap. Objects skipped in step 3 (strong_count was
                // 0) have none stored and are traversed here instead.
                let computed;
                let children: &[NonNull<PyObject>] = match referent_ranges.get(&ptr) {
                    Some(&(start, end)) => &referent_ptrs[start..end],
                    None => {
                        computed = unsafe { obj.gc_get_referent_ptrs() };
                        &computed
                    }
                };
                for &child_ptr in children {
                    // SAFETY: as in step 3, the referents are live.
                    let child = unsafe { child_ptr.as_ref() };
                    if child.gc_owner() == lists.owner
                        && child.is_gc_collecting()
                        && child.mark_gc_reachable()
                    {
                        worklist.push(GcPtr(child_ptr));
                    }
                }
            }
        }

        // Step 5: Split the candidates on what step 4 concluded, and hand the
        // headers back: nothing past here reads `gc_refs`, and a candidate that
        // kept the bit would be passed over by every later collection.
        let mut reachable: Vec<GcPtr> = Vec::new();
        let mut unreachable: Vec<GcPtr> = Vec::new();
        for &ptr in &candidate_ptrs {
            let obj = unsafe { ptr.0.as_ref() };
            if obj.gc_refs() == GC_REACHABLE {
                reachable.push(ptr);
            } else {
                unreachable.push(ptr);
            }
            obj.end_gc_refs();
        }

        // With the world stopped, every frame on any thread's call stack is a
        // live root that is externally referenced and must have been
        // classified reachable. A running frame appearing in `unreachable`
        // would mean the reachability analysis observed its interpreter state
        // as garbage — the exact hazard the barrier exists to prevent.
        // Verify no running frame is classified unreachable.
        // Walk the TLS frame chain (CURRENT_FRAME) instead of top_frame,
        // because stack-allocated frames update only CURRENT_FRAME (via
        // set_current_frame_nosave), not top_frame.
        #[cfg(all(unix, feature = "threading", debug_assertions))]
        if stw.is_stopped() {
            let unreachable_set: GcSet<GcPtr> = unreachable.iter().copied().collect();
            let mut cur = crate::vm::thread::get_current_frame();
            while !cur.is_null() {
                let iframe = unsafe { &*cur };
                if let Some(fo) = iframe.frame_obj() {
                    let obj = fo.as_object();
                    let ptr = GcPtr(NonNull::from(obj));
                    debug_assert!(
                        !unreachable_set.contains(&ptr),
                        "running frame {obj:p} classified unreachable during GC"
                    );
                }
                cur = iframe.previous();
            }
        }

        // Create strong references while read locks are still held.
        // After dropping gen_locks, other threads can untrack+free objects,
        // making the raw pointers in `reachable`/`unreachable` dangling.
        // Strong refs keep objects alive for later phases.
        //
        // Use try_to_owned() (CAS-based) instead of strong_count()+to_owned()
        // to prevent a TOCTOU race: another thread can dec() the count to 0
        // between the check and the increment, causing a use-after-free when
        // the destroying thread eventually frees the memory.
        let survivor_refs: Vec<PyObjectRef> = reachable
            .iter()
            .filter_map(|ptr| {
                let obj = unsafe { ptr.0.as_ref() };
                obj.try_to_owned()
            })
            .collect();

        let unreachable_refs: Vec<crate::PyObjectRef> = unreachable
            .iter()
            .filter_map(|ptr| {
                let obj = unsafe { ptr.0.as_ref() };
                obj.try_to_owned()
            })
            .collect();

        // The pointer-reading phases are done: strong references now pin every
        // survivor and unreachable object, so the remaining phases can run with
        // the world restarted. Finalizers and tp_clear must not run under
        // stop-the-world — they execute arbitrary Python — and they only touch
        // dead/husk objects, never a running frame.
        drop(gen_locks);
        for tuple in &atomic_tuples {
            // SAFETY: pinned exact tuples; no thread can insert a new edge
            // between the atomic check and untracking while stopped.
            untrack_failures
                .extend(unsafe { try_untrack_object(NonNull::from(tuple.as_ref())) }.err());
        }
        #[cfg(feature = "threading")]
        stw.restart();
        untrack_failures
            .drain(..)
            .for_each(|failure| failure.write());
        drop(atomic_tuples);

        if debug.contains(GcDebugFlags::STATS) {
            write_gc_debug(format_args!(
                "gc: collecting {candidates} objects from generations 0..={generation}"
            ));
            write_gc_debug(format_args!(
                "gc: {} reachable, {} unreachable",
                reachable.len(),
                unreachable.len()
            ));
        }

        if unreachable.is_empty() {
            lists.promote_survivors(generation, &survivor_refs);
            let reset_end = if generation >= 2 { 2 } else { generation + 1 };
            for count in lists.counts.iter().take(reset_end) {
                count.store(0, Ordering::Relaxed);
            }

            let duration = elapsed_secs(start_time);

            self.generations[generation].update_stats(0, 0, candidates, duration);
            return CollectResult {
                collected: 0,
                uncollectable: 0,
                candidates,
                duration,
            };
        }

        // Step 6: Finalize unreachable objects and handle resurrection

        if unreachable_refs.is_empty() {
            lists.promote_survivors(generation, &survivor_refs);
            let reset_end = if generation >= 2 { 2 } else { generation + 1 };
            for count in lists.counts.iter().take(reset_end) {
                count.store(0, Ordering::Relaxed);
            }

            let duration = elapsed_secs(start_time);

            self.generations[generation].update_stats(0, 0, candidates, duration);
            return CollectResult {
                collected: 0,
                uncollectable: 0,
                candidates,
                duration,
            };
        }

        // 6b: Record initial strong counts (for resurrection detection)
        let initial_counts: GcMap<GcPtr, usize> = unreachable_refs
            .iter()
            .map(|obj| {
                let ptr = GcPtr(core::ptr::NonNull::from(obj.as_ref()));
                (ptr, obj.strong_count())
            })
            .collect();

        // 6c: Clear callback-bearing weakrefs BEFORE calling __del__. Keep
        // callback-free weakrefs usable throughout finalization.
        let unreachable_set: GcSet<GcPtr> = unreachable.iter().copied().collect();
        let is_unreachable =
            |obj: &PyObject| unreachable_set.contains(&GcPtr(core::ptr::NonNull::from(obj)));
        let mut all_callbacks: Vec<(crate::PyRef<crate::object::PyWeak>, crate::PyObjectRef)> =
            Vec::new();
        for obj_ref in &unreachable_refs {
            let callbacks = obj_ref.gc_clear_weakrefs_collect_callbacks(&is_unreachable);
            all_callbacks.extend(callbacks);
        }
        for (wr, cb) in all_callbacks {
            crate::vm::thread::with_vm(&cb, |vm| {
                let _raised = vm.preserve_raised_exception();
                if let Err(e) = cb.call((wr.clone(),), vm) {
                    vm.run_unraisable(e, Some("weakref callback".to_owned()), cb.clone());
                }
            });
        }

        // 6d: Call __del__ on unreachable objects (skip already-finalized).
        // try_call_finalizer() internally checks gc_finalized() and sets it,
        // so we must NOT set it beforehand.
        for obj_ref in &unreachable_refs {
            obj_ref.try_call_finalizer();
        }

        // Detect resurrection
        let mut resurrected_set: GcSet<GcPtr> = GcSet::default();

        for obj in &unreachable_refs {
            let ptr = GcPtr(core::ptr::NonNull::from(obj.as_ref()));
            let initial = initial_counts.get(&ptr).copied().unwrap_or(1);
            if obj.strong_count() > initial {
                resurrected_set.insert(ptr);
            }
        }

        // Transitive resurrection
        let mut worklist: Vec<GcPtr> = resurrected_set.iter().copied().collect();
        while let Some(ptr) = worklist.pop() {
            let obj = unsafe { ptr.0.as_ref() };
            let referent_ptrs = unsafe { obj.gc_get_referent_ptrs() };
            for child_ptr in referent_ptrs {
                let child_gc_ptr = GcPtr(child_ptr);
                if unreachable_set.contains(&child_gc_ptr) && resurrected_set.insert(child_gc_ptr) {
                    worklist.push(child_gc_ptr);
                }
            }
        }

        // Partition into resurrected and truly dead
        let (resurrected, truly_dead): (Vec<_>, Vec<_>) =
            unreachable_refs.into_iter().partition(|obj| {
                let ptr = GcPtr(core::ptr::NonNull::from(obj.as_ref()));
                resurrected_set.contains(&ptr)
            });

        if debug.contains(GcDebugFlags::STATS) {
            write_gc_debug(format_args!(
                "gc: {} resurrected, {} truly dead",
                resurrected.len(),
                truly_dead.len()
            ));
        }

        // Compute collected count (exclude instance dicts in truly_dead)
        let collected = {
            let dead_ptrs: GcSet<usize> = truly_dead
                .iter()
                .map(|obj| obj.as_ref() as *const PyObject as usize)
                .collect();
            let instance_dict_count = truly_dead
                .iter()
                .filter(|obj| {
                    if let Some(dict_ref) = obj.dict() {
                        dead_ptrs.contains(&(dict_ref.as_object() as *const PyObject as usize))
                    } else {
                        false
                    }
                })
                .count();
            truly_dead.len() - instance_dict_count
        };

        // Promote survivors to next generation BEFORE tp_clear.
        // move_legacy_finalizer_reachable → delete_garbage order ensures
        // survivor_refs are dropped before tp_clear, so reachable objects
        // aren't kept alive beyond the deferred-drop phase.
        lists.promote_survivors(generation, &survivor_refs);
        drop(survivor_refs);

        // Resurrected objects stay tracked and survive this collection too.
        lists.promote_survivors(generation, &resurrected);
        drop(resurrected);

        if debug.contains(GcDebugFlags::COLLECTABLE) {
            for obj in &truly_dead {
                write_gc_debug(format_args!(
                    "gc: collectable <{} {:p}>",
                    obj.class().name(),
                    obj.as_ref()
                ));
            }
        }

        if debug.contains(GcDebugFlags::SAVEALL) {
            lists.promote_survivors(generation, &truly_dead);
            let mut garbage_guard = self.garbage.lock();
            for obj_ref in &truly_dead {
                garbage_guard.push(obj_ref.clone());
            }
        }

        if !truly_dead.is_empty() {
            // Break cycles by clearing references (tp_clear)
            // Use deferred drop context to prevent stack overflow.
            // With DEBUG_SAVEALL the objects stay reachable through
            // gc.garbage, so they must not be cleared (delete_garbage
            // skips tp_clear for saved objects).
            let save_all = debug.contains(GcDebugFlags::SAVEALL);

            // Callback-free weakrefs remain usable during finalizers, so a
            // thread can still acquire an external reference at this point.
            // Stop before taking generation/list locks, and keep the final
            // liveness check and weakref closure in the same stopped phase.
            // No callbacks, finalizers or tp_clear may run under this guard.
            #[cfg(feature = "threading")]
            let mut clear_stw = self.stop_the_world();

            // Untrack dead objects BEFORE clearing them, mirroring the
            // untrack-then-clear ordering of the refcount dealloc path.
            // A cleared object (e.g. a frame husk with iframe == None) must
            // never be observable through the generation lists, or another
            // thread could obtain a strong reference via gc.get_objects()
            // and access the cleared payload.
            let mut late_resurrected: GcSet<GcPtr> = GcSet::default();
            let mut dead_cells = Vec::new();
            if !save_all {
                let mut expected_counts: GcMap<GcPtr, usize> = GcMap::default();
                for obj_ref in &truly_dead {
                    let obj = obj_ref.as_ref();
                    if obj.is_gc_tracked() {
                        untrack_failures
                            .extend(unsafe { try_untrack_object(NonNull::from(obj)) }.err());
                    }
                    // One strong reference held by the `truly_dead` vec itself.
                    expected_counts.insert(GcPtr(NonNull::from(obj)), 1);
                }
                // With the world stopped and these objects off the generation
                // lists, count references from within the dead set. Any surplus
                // means an external reference appeared before this stopped phase
                // (late resurrection), and the object must not be cleared.
                let mut referents: GcMap<GcPtr, Vec<NonNull<PyObject>>> = GcMap::default();
                for obj_ref in &truly_dead {
                    let referent_ptrs = unsafe { obj_ref.gc_get_referent_ptrs() };
                    for child_ptr in &referent_ptrs {
                        if let Some(n) = expected_counts.get_mut(&GcPtr(*child_ptr)) {
                            *n += 1;
                        }
                    }
                    referents.insert(GcPtr(NonNull::from(obj_ref.as_ref())), referent_ptrs);
                }
                if let Some(cells) = last_cells {
                    cells.traverse(&mut |child| {
                        if let Some(n) = expected_counts.get_mut(&GcPtr(NonNull::from(child))) {
                            *n += 1;
                        }
                    });
                }
                let mut worklist: Vec<GcPtr> = Vec::new();
                for obj_ref in &truly_dead {
                    let ptr = GcPtr(NonNull::from(obj_ref.as_ref()));
                    if obj_ref.strong_count() > expected_counts[&ptr]
                        && late_resurrected.insert(ptr)
                    {
                        worklist.push(ptr);
                    }
                }
                // A holder of a late-resurrected object can reach its referents,
                // so everything reachable from it must stay intact as well.
                while let Some(ptr) = worklist.pop() {
                    let Some(referent_ptrs) = referents.get(&ptr) else {
                        continue;
                    };
                    for child_ptr in referent_ptrs {
                        let child = GcPtr(*child_ptr);
                        if expected_counts.contains_key(&child) && late_resurrected.insert(child) {
                            worklist.push(child);
                        }
                    }
                }
                // Re-track late-resurrected objects so a future collection can
                // retry once the external references are released.
                #[expect(
                    clippy::iter_over_hash_type,
                    reason = "Iteration order doesn't matter here"
                )]
                for &ptr in &late_resurrected {
                    unsafe { lists.track_object(ptr.0) };
                }
                // Finalizers could still use the cells. Nothing may find what
                // tp_clear leaves of their values.
                if let Some(cells) = last_cells {
                    dead_cells = cells.take_dead(|obj| {
                        let ptr = GcPtr(NonNull::from(obj));
                        expected_counts.contains_key(&ptr) && !late_resurrected.contains(&ptr)
                    });
                }
            }
            // Clear every weakref in or pointing to objects that will be
            // cleared, including weakrefs created by finalizers. Do not run
            // or drop callbacks here: all objects must remain intact until
            // this pass finishes. Resurrected objects retain their weakrefs.
            for obj_ref in &truly_dead {
                if !late_resurrected.contains(&GcPtr(NonNull::from(obj_ref.as_ref()))) {
                    obj_ref.gc_clear_weakrefs();
                }
            }
            // Every remaining dead object is now unreachable through both
            // generation lists and weakrefs. Resume before tp_clear can release
            // edges or invoke arbitrary Python through deallocation.
            #[cfg(feature = "threading")]
            clear_stw.restart();
            untrack_failures.iter().for_each(UntrackFailure::write);
            rustpython_common::refcount::with_deferred_drops(|| {
                drop(dead_cells);
                if !save_all {
                    for obj_ref in &truly_dead {
                        let obj = obj_ref.as_ref();
                        if late_resurrected.contains(&GcPtr(NonNull::from(obj))) {
                            continue;
                        }
                        if obj.gc_has_clear() {
                            let _edges = unsafe { obj.gc_clear() };
                        }
                    }
                }
                drop(truly_dead);
            });
        }

        // Reset counts for generations whose objects were promoted away.
        // For gen2 (oldest), survivors stay in-place so don't reset gen2 count.
        let reset_end = if generation >= 2 { 2 } else { generation + 1 };
        for count in lists.counts.iter().take(reset_end) {
            count.store(0, Ordering::Relaxed);
        }

        let duration = elapsed_secs(start_time);

        self.generations[generation].update_stats(collected, 0, candidates, duration);

        CollectResult {
            collected,
            uncollectable: 0,
            candidates,
            duration,
        }
    }
}

impl GcLists {
    /// Promote surviving objects to the next generation, or gen2 for a full collection.
    ///
    /// `survivors` must be strong references (`PyObjectRef`) to keep objects alive,
    /// since the generation read locks are released before this is called.
    ///
    /// Holds both source and destination list locks simultaneously to prevent
    /// a race where concurrent `untrack_object` reads a stale `gc_generation`
    /// and operates on the wrong list.
    fn promote_survivors(&self, from_gen: usize, survivors: &[PyObjectRef]) {
        let next_gen = (from_gen + 1).min(2);

        // The world has restarted by this point. Batch lock acquisition and
        // counter updates, but bound each batch so other interpreters can keep
        // tracking and untracking objects between batches.
        for batch in survivors.chunks(256) {
            for src_gen in 0..next_gen {
                // Lock both source and destination lists simultaneously.
                // Always ascending order (src_gen < next_gen) → no deadlock.
                let mut src = self.generation_lists[src_gen].write();
                let mut dst = self.generation_lists[next_gen].write();
                let mut promoted = 0;

                for obj_ref in batch {
                    let obj = obj_ref.as_ref();
                    // Re-check under locks: object might have been untracked concurrently
                    if obj.gc_generation() as usize != src_gen || !obj.is_gc_tracked() {
                        continue;
                    }

                    let ptr = NonNull::from(obj);
                    if unsafe { src.remove(ptr) }.is_some() {
                        dst.push_front(ptr);
                        obj.set_gc_generation(next_gen as u8);
                        promoted += 1;
                    }
                }

                if promoted != 0 {
                    let _ = self.counts[src_gen].try_update(
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                        |count| Some(count.saturating_sub(promoted)),
                    );
                    self.counts[next_gen].fetch_add(promoted, Ordering::Relaxed);
                }
            }
        }
    }

    /// Get count of frozen objects
    fn get_freeze_count(&self) -> usize {
        self.permanent_count.load(Ordering::Relaxed)
    }

    /// Freeze the collectable objects (move them to the permanent generation).
    /// Lock order: generation_lists[i] → permanent_list (consistent with unfreeze).
    fn freeze(&self) {
        let mut count = 0usize;

        for (gen_idx, gen_list) in self.generation_lists.iter().enumerate() {
            let mut list = gen_list.write();
            let mut perm = self.permanent_list.write();
            while let Some(ptr) = list.pop_front() {
                perm.push_front(ptr);
                unsafe { ptr.as_ref().set_gc_generation(GC_PERMANENT) };
                count += 1;
                release_count(&self.counts[gen_idx]);
            }
        }

        self.permanent_count.fetch_add(count, Ordering::Relaxed);
    }

    /// Unfreeze the frozen objects (move them from permanent to gen2).
    /// Lock order: generation_lists[2] → permanent_list (consistent with freeze).
    fn unfreeze(&self) {
        let mut count = 0usize;

        {
            let mut gen2 = self.generation_lists[2].write();
            let mut perm_list = self.permanent_list.write();
            while let Some(ptr) = perm_list.pop_front() {
                gen2.push_front(ptr);
                unsafe { ptr.as_ref().set_gc_generation(2) };
                count += 1;
            }
            let _ = self.permanent_count.try_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |permanent| Some(permanent.saturating_sub(count)),
            );
        }

        self.counts[2].fetch_add(count, Ordering::Relaxed);
    }

    /// Reset all locks to unlocked state after fork().
    ///
    /// After fork(), only the forking thread survives. Any lock held by another
    /// thread is permanently stuck. This resets them by zeroing the raw bytes.
    ///
    /// # Safety
    /// Must only be called after fork() in the child process when no other
    /// threads exist. The calling thread must NOT hold any of these locks.
    #[cfg(all(unix, feature = "threading", feature = "fork"))]
    unsafe fn reinit_after_fork(&self) {
        use crate::common::lock::{reinit_mutex_after_fork, reinit_rwlock_after_fork};

        unsafe {
            reinit_mutex_after_fork(&self.collecting);

            for rw in &self.generation_lists {
                reinit_rwlock_after_fork(rw);
            }
            reinit_rwlock_after_fork(&self.permanent_list);
        }
    }
}

/// An automatic collection.
#[cfg(feature = "threading")]
const COLLECT: u8 = 1;
/// Releasing the buffers in `releases`.
#[cfg(feature = "threading")]
const RELEASE: u8 = 2;

/// Per-interpreter garbage collector state (≈ `PyInterpreterState.gc`).
///
/// An interpreter collects only the objects it tracks, which are the ones on its
/// `lists`. The rest is the policy applied to them and the results: whether
/// collections run automatically, and where uncollectable objects end up.
pub struct GcInterpreterState {
    /// The objects this interpreter tracks. The same lists for its whole life.
    lists: &'static GcLists,
    /// Per-generation thresholds and statistics.
    pub generations: [GcGeneration; 3],
    /// GC enabled flag
    enabled: AtomicBool,
    /// What to do at this interpreter's next safepoint: [`COLLECT`], [`RELEASE`].
    #[cfg(feature = "threading")]
    scheduled: AtomicU8,
    /// Buffers of this interpreter's objects that another interpreter is done
    /// with, for [`RELEASE`]. `None` once it no longer releases any.
    #[cfg(feature = "threading")]
    releases: PyMutex<Option<Vec<PyBuffer>>>,
    /// Debug flags
    debug: AtomicU32,
    /// Uncollectable objects saved by this interpreter's collections, drained
    /// into `py_garbage` by `gc.collect()`.
    pub garbage: PyMutex<Vec<PyObjectRef>>,
    /// `gc.garbage`. Allocated by [`Self::init`].
    py_garbage: OnceCell<PyListRef>,
    /// `gc.callbacks`. Allocated by [`Self::init`].
    py_callbacks: OnceCell<PyListRef>,
}

impl Default for GcInterpreterState {
    fn default() -> Self {
        Self::new()
    }
}

impl GcInterpreterState {
    /// `_PyGC_InitState`: thresholds, counters, and empty lists. Allocates no
    /// Python object, since the interpreter is not current yet.
    ///
    /// # Panics
    /// When 65535 interpreters are alive.
    #[must_use]
    pub fn new() -> Self {
        Self {
            lists: gc_lists_table().acquire(),
            generations: [
                GcGeneration::new(2000), // young
                GcGeneration::new(10),   // old[0]
                GcGeneration::new(0),    // old[1]
            ],
            enabled: AtomicBool::new(true),
            #[cfg(feature = "threading")]
            scheduled: AtomicU8::new(0),
            #[cfg(feature = "threading")]
            releases: PyMutex::new(Some(Vec::new())),
            debug: AtomicU32::new(0),
            garbage: PyMutex::new(Vec::new()),
            py_garbage: OnceCell::new(),
            py_callbacks: OnceCell::new(),
        }
    }

    /// `_PyGC_Init`: allocate `gc.garbage` and `gc.callbacks`. Runs once this
    /// interpreter is current, so that it owns them.
    pub(crate) fn init(&self, ctx: &crate::vm::Context) {
        self.py_garbage.get_or_init(|| ctx.new_list(Vec::new()));
        self.py_callbacks.get_or_init(|| ctx.new_list(Vec::new()));
    }

    /// Empty `gc.garbage` and `gc.callbacks`.
    pub(crate) fn clear_garbage_and_callbacks(&self) {
        // Drop each batch once its lock is released, since that can run Python.
        let garbage = core::mem::take(&mut *self.garbage.lock());
        drop(garbage);
        for list in [&self.py_garbage, &self.py_callbacks] {
            if let Some(list) = list.get() {
                let items = core::mem::take(&mut *list.borrow_vec_mut());
                drop(items);
            }
        }
    }

    #[inline]
    pub fn py_garbage(&self) -> &PyListRef {
        self.py_garbage
            .get()
            .expect("gc.garbage is allocated once the interpreter is current")
    }

    #[inline]
    pub fn py_callbacks(&self) -> &PyListRef {
        self.py_callbacks
            .get()
            .expect("gc.callbacks is allocated once the interpreter is current")
    }

    /// Check if GC is enabled.
    ///
    /// Relaxed, like [`GcGeneration::threshold`]: it is read once per
    /// allocation, and an allocation racing `gc.disable()` may use either value.
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Leave requests pending while a collector is busy, without repeatedly
    /// entering the bytecode loop's slow path during its Python callbacks.
    #[cfg(feature = "threading")]
    #[inline]
    pub(crate) fn work_ready(&self) -> bool {
        self.scheduled.load(Ordering::Relaxed) != 0 && !self.lists.collecting.is_locked()
    }

    /// Do what was scheduled for this safepoint, on a thread of this interpreter.
    #[cfg(feature = "threading")]
    pub(crate) fn run_scheduled(&self) {
        if !self.work_ready() {
            return;
        }
        let scheduled = self.scheduled.load(Ordering::Relaxed);
        if scheduled & RELEASE != 0 {
            self.release_buffers();
        }
        if scheduled & COLLECT != 0 {
            self.collect(0);
        }
    }

    /// Have this interpreter release `buffer` (`_PyBuffer_ReleaseInInterpreter`).
    ///
    /// Releasing it may drop the exporter, and with it change this interpreter's
    /// objects or run their finalizers. Only its own threads may do that, since
    /// a collection stops no others. Give the buffer back if this interpreter
    /// is past the point where it can do so.
    #[cfg(feature = "threading")]
    pub(crate) fn schedule_release(&self, buffer: PyBuffer) -> Result<(), PyBuffer> {
        let mut releases = self.releases.lock();
        let Some(releases) = &mut *releases else {
            return Err(buffer);
        };
        releases.push(buffer);
        self.scheduled.fetch_or(RELEASE, Ordering::Release);
        Ok(())
    }

    #[cfg(feature = "threading")]
    pub(crate) fn release_buffers(&self) {
        self.scheduled.fetch_and(!RELEASE, Ordering::Acquire);
        // Drop them once the lock is released, since that can run Python.
        let buffers = self.releases.lock().as_mut().map(core::mem::take);
        drop(buffers);
    }

    /// Release the scheduled buffers and accept no more.
    #[cfg(feature = "threading")]
    pub(crate) fn finish_releases(&self) {
        self.scheduled.fetch_and(!RELEASE, Ordering::Acquire);
        let buffers = self.releases.lock().take();
        drop(buffers);
    }

    /// Enable GC
    pub fn enable(&self) {
        self.enabled.store(true, Ordering::Relaxed);
    }

    /// Disable GC
    pub fn disable(&self) {
        self.enabled.store(false, Ordering::Relaxed);
    }

    /// Get debug flags
    pub fn get_debug(&self) -> GcDebugFlags {
        GcDebugFlags::from_bits_retain(self.debug.load(Ordering::SeqCst))
    }

    /// Set debug flags
    pub fn set_debug(&self, flags: GcDebugFlags) {
        self.debug.store(flags.bits(), Ordering::SeqCst);
    }

    /// Get thresholds for all generations
    pub fn get_threshold(&self) -> (i32, i32, i32) {
        (
            self.generations[0].threshold(),
            self.generations[1].threshold(),
            self.generations[2].threshold(),
        )
    }

    /// Set thresholds
    pub fn set_threshold(&self, t0: i32, t1: Option<i32>, t2: Option<i32>) {
        self.generations[0].set_threshold(t0);
        if let Some(t1) = t1 {
            self.generations[1].set_threshold(t1);
        }
        if let Some(t2) = t2 {
            self.generations[2].set_threshold(t2);
        }
    }

    /// Get statistics for all generations
    pub fn get_stats(&self) -> [GcStats; 3] {
        [
            self.generations[0].stats(),
            self.generations[1].stats(),
            self.generations[2].stats(),
        ]
    }

    /// Perform garbage collection on the given generation
    pub fn collect(&self, generation: usize) -> CollectResult {
        self.collect_inner(generation, false)
    }

    /// Force collection even if GC is disabled (for manual gc.collect() calls)
    pub fn collect_force(&self, generation: usize) -> CollectResult {
        self.collect_inner(generation, true)
    }

    /// The last collection of an interpreter with these `cells`. Their values
    /// are collected if nothing else uses them, but stay in place until every
    /// finalizer has run, so that finalizers get the same ones as before.
    pub(crate) fn collect_last(&self, cells: &InterpreterCells) -> CollectResult {
        self.collect_with_callbacks(2, true, Some(cells), || {}, |_| {})
    }

    /// Keep the existing collector exclusion active through Python callbacks.
    pub(crate) fn collect_force_with_callbacks(
        &self,
        generation: usize,
        before: impl FnOnce(),
        after: impl FnOnce(&CollectResult),
    ) -> CollectResult {
        self.collect_with_callbacks(generation, true, None, before, after)
    }

    /// Get the number of objects this interpreter tracks per generation.
    pub fn get_count(&self) -> (usize, usize, usize) {
        self.lists.get_count()
    }

    /// Get the number of objects this interpreter froze.
    pub fn get_freeze_count(&self) -> usize {
        self.lists.get_freeze_count()
    }

    /// The objects this interpreter tracks (for gc.get_objects).
    pub fn get_objects(&self, generation: Option<i32>) -> Vec<PyObjectRef> {
        self.lists.get_objects(generation, true)
    }

    /// Public introspection excludes permanent objects, unlike shutdown's
    /// internal snapshot, which must still be able to reach frozen objects.
    pub(crate) fn get_objects_for_introspection(
        &self,
        generation: Option<i32>,
    ) -> Vec<PyObjectRef> {
        self.lists.get_objects(generation, false)
    }

    /// Move the objects this interpreter could collect into the permanent
    /// generation.
    pub fn freeze(&self) {
        self.lists.freeze();
    }

    /// Move them back out of it.
    pub fn unfreeze(&self) {
        self.lists.unfreeze();
    }

    /// Reset this interpreter's GC locks to unlocked state after fork().
    ///
    /// # Safety
    /// Must only be called after fork() in the child process when no other
    /// threads exist. The calling thread must NOT hold any of these locks.
    #[cfg(all(unix, feature = "threading", feature = "fork"))]
    pub unsafe fn reinit_after_fork(&self) {
        unsafe {
            self.lists.reinit_after_fork();
            crate::common::lock::reinit_mutex_after_fork(&self.garbage);
            #[cfg(feature = "threading")]
            crate::common::lock::reinit_mutex_after_fork(&self.releases);
            for generation in &self.generations {
                generation.reinit_stats_after_fork();
            }
        }
    }
}

impl Drop for GcInterpreterState {
    /// `_PyGC_Fini`.
    ///
    /// Runs when the `PyGlobalState` this belongs to drops, not when the
    /// interpreter is finalized: a daemon thread, or a handle that is never
    /// finalized, can still allocate after that. Objects are tracked through a
    /// VM on this thread's VM stack, and each of those keeps its state alive,
    /// so by now no thread can track one here. Whatever `PyGlobalState` frees
    /// after this is untracked already.
    fn drop(&mut self) {
        self.garbage.get_mut().clear();
        // Only an interpreter that was not finalized has any left. This can be
        // running in another one, where releasing them would run their hooks.
        #[cfg(feature = "threading")]
        core::mem::forget(self.releases.get_mut().take());
        self.py_garbage.take();
        self.py_callbacks.take();

        self.lists.untrack_all();
        gc_lists_table().release(self.lists);
    }
}

/// An object whose header names a list it is not on.
struct UntrackFailure {
    obj: NonNull<PyObject>,
    generation: u8,
}

impl UntrackFailure {
    /// The object must still be alive, and no list lock held.
    #[cold]
    fn write(&self) {
        let Self { obj, generation } = *self;
        // SAFETY: the caller keeps the object alive.
        let obj_ref = unsafe { obj.as_ref() };
        write_gc_debug(format_args!(
            "GC WARNING: untrack_object failed to remove obj={obj:p} from gen={generation}, \
             tracked={}, gc_gen={}",
            obj_ref.is_gc_tracked(),
            obj_ref.gc_generation()
        ));
    }
}

/// Untrack an object (remove from GC lists), whichever interpreter tracks it.
/// No-op if it is not tracked.
///
/// # Safety
/// obj must be a valid pointer to a PyObject.
/// The object's memory must still be valid (pointers are read).
pub unsafe fn untrack_object(obj: NonNull<PyObject>) {
    if let Err(failure) = unsafe { try_untrack_object(obj) } {
        failure.write();
    }
}

/// [`untrack_object`], for a caller that cannot write a failure where it is.
/// O(1) — intrusive linked list remove by node pointer.
///
/// # Safety
/// As for [`untrack_object`].
unsafe fn try_untrack_object(obj: NonNull<PyObject>) -> Result<(), UntrackFailure> {
    let obj_ref = unsafe { obj.as_ref() };

    loop {
        // Acquire: a thread emptying the lists may have stored this without
        // holding a reference, and the caller may be about to free the object.
        let generation = obj_ref.gc_generation_acquire();
        if generation == GC_UNTRACKED {
            return Ok(());
        }
        let owner = obj_ref.gc_owner();
        let Some((list_lock, count)) = gc_lists_table().get(owner).list_of(generation) else {
            return Ok(());
        };

        let mut list = list_lock.write();
        // What named this list was read without its lock. The object may have
        // been promoted since, or untracked because its interpreter is gone, in
        // which case these lists may belong to another interpreter by now.
        // Only the two together say that it is on this list.
        if obj_ref.gc_owner() != owner || obj_ref.gc_generation() != generation {
            continue;
        }
        if unsafe { list.remove(obj) }.is_none() {
            // Object claims to be in this generation but wasn't found in the list.
            // This indicates a bug: the object was already removed from the list
            // without updating gc_generation, or was never inserted.
            return Err(UntrackFailure { obj, generation });
        }
        release_count(count);
        obj_ref.clear_gc_tracked();
        obj_ref.set_gc_generation(GC_UNTRACKED);
        return Ok(());
    }
}

/// Track an object under the interpreter running now. With none running it is
/// left untracked, since there is no list for it.
///
/// # Safety
/// obj must be a valid pointer to an untracked PyObject.
pub unsafe fn track_object(obj: NonNull<PyObject>) {
    if let Some(gc) = crate::vm::thread::current_gc_state() {
        // SAFETY: the pointee is owned by the `PyGlobalState` of the VM on top of
        // this thread's VM stack, which outlives the section this call runs in.
        unsafe { gc.as_ref().lists.track_object(obj) };
    }
}

/// Track a freshly allocated object under the interpreter running now, and let
/// it collect if the allocation pushed gen0 past its threshold.
///
/// # Safety
/// obj must be a valid pointer to an untracked PyObject with freshly zeroed `gc_bits`.
#[inline]
pub(crate) unsafe fn track_new_object(obj: NonNull<PyObject>) {
    unsafe { track_new_object_impl(obj, true) };
}

/// Track fresh internal storage, optionally allowing collection before its
/// caller publishes it.
///
/// # Safety
/// obj must be a valid pointer to an untracked PyObject with freshly zeroed `gc_bits`.
#[inline]
pub(crate) unsafe fn track_new_object_impl(obj: NonNull<PyObject>, allow_collection: bool) {
    let Some(gc) = crate::vm::thread::current_gc_state() else {
        // No interpreter is running, so none would own the object: leave it
        // untracked.
        return;
    };
    // SAFETY: as in `track_object`.
    let gc = unsafe { gc.as_ref() };
    unsafe { gc.lists.track_object_fresh(obj) };
    if allow_collection {
        gc.maybe_collect();
    }
}

/// Track a generator (or coroutine, or async generator) together with the
/// frame it owns, and let the pair collect if it pushed gen0 past its
/// threshold.
///
/// # Safety
/// Both must be valid pointers to distinct PyObjects that are not already
/// tracked and whose `gc_bits` is still `0`.
pub(crate) unsafe fn track_new_pair(obj: NonNull<PyObject>, frame: NonNull<PyObject>) {
    let Some(gc) = crate::vm::thread::current_gc_state() else {
        // As in `track_new_object_impl`: no owner, so neither is tracked.
        return;
    };
    // SAFETY: as in `track_object`.
    let gc = unsafe { gc.as_ref() };
    unsafe { gc.lists.track_pair_fresh(obj, frame) };
    gc.maybe_collect();
}

#[cfg(test)]
impl GcInterpreterState {
    /// Call `f` on every object this interpreter tracks, and with whether its
    /// header says so. `f` runs under a list lock, so it must not allocate or
    /// drop a tracked object.
    pub(crate) fn for_each_tracked(&self, mut f: impl FnMut(&PyObject, bool)) {
        let lists = self.lists;
        for list in lists.generation_lists.iter().chain([&lists.permanent_list]) {
            for obj in list.read().iter() {
                f(obj, obj.gc_owner() == lists.owner);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interpreter_state() -> GcInterpreterState {
        GcInterpreterState::new()
    }

    #[test]
    fn gc_state_default() {
        let state = interpreter_state();
        assert!(state.is_enabled());
        assert_eq!(state.get_debug(), GcDebugFlags::empty());
        assert_eq!(state.get_threshold(), (2000, 10, 0));
    }

    #[test]
    fn gc_enable_disable() {
        let state = interpreter_state();
        assert!(state.is_enabled());
        state.disable();
        assert!(!state.is_enabled());
        state.enable();
        assert!(state.is_enabled());
    }

    #[test]
    fn gc_threshold() {
        let state = interpreter_state();
        state.set_threshold(100, Some(20), Some(30));
        assert_eq!(state.get_threshold(), (100, 20, 30));
    }

    #[test]
    fn gc_debug_flags() {
        let state = interpreter_state();
        state.set_debug(GcDebugFlags::STATS | GcDebugFlags::COLLECTABLE);
        assert_eq!(
            state.get_debug(),
            GcDebugFlags::STATS | GcDebugFlags::COLLECTABLE
        );
    }

    /// Live interpreters never share lists, or their collections would reach
    /// each other's objects.
    #[test]
    fn gc_owner_tags_are_distinct_while_live() {
        let first = interpreter_state();
        let second = interpreter_state();
        assert_ne!(first.lists.owner, second.lists.owner);
        assert_ne!(first.lists.owner, GC_NO_OWNER);
        assert_ne!(second.lists.owner, GC_NO_OWNER);
    }

    #[test]
    fn gc_lists_table_reuses_released_lists() {
        let table = GcListsTable::new();
        let lists: Vec<_> = (0..100).map(|_| table.acquire()).collect();
        for (index, lists) in lists.iter().enumerate() {
            assert_eq!(usize::from(lists.owner), index + 1);
            assert!(core::ptr::eq(*lists, table.get(lists.owner)));
        }

        table.release(lists[6]);
        table.release(lists[41]);
        assert_eq!(table.acquire().owner, 42);
        assert_eq!(table.acquire().owner, 7);
        assert_eq!(table.acquire().owner, 101);
        // The buckets of this private table are leaked, like those of the real
        // one.
    }

    /// Other threads can be freeing the objects an interpreter leaves behind
    /// while it goes away and its lists pass to the next one.
    #[cfg(feature = "threading")]
    #[test]
    fn untracking_races_with_reuse_of_the_lists() {
        use std::sync::Barrier;

        fn track_lists(state: &GcInterpreterState, count: usize) -> Vec<PyObjectRef> {
            let ctx = crate::vm::Context::genesis();
            (0..count)
                .map(|_| {
                    let obj: PyObjectRef = ctx.new_list(Vec::new()).into();
                    unsafe { state.lists.track_object(NonNull::from(obj.as_ref())) };
                    obj
                })
                .collect()
        }

        for round in 0..300 {
            let state = interpreter_state();
            let mut left_behind = track_lists(&state, 600);
            // Free from either end of the list the drop below empties.
            if round % 2 == 0 {
                left_behind.reverse();
            }
            let start = Barrier::new(3);
            std::thread::scope(|scope| {
                for objects in [left_behind.split_off(300), left_behind] {
                    let start = &start;
                    scope.spawn(move || {
                        start.wait();
                        drop(objects);
                    });
                }
                start.wait();
                drop(state);
                let next = interpreter_state();
                let objects = track_lists(&next, 100);
                let tracked = next.get_objects(None);
                assert_eq!(tracked.len(), objects.len());
                drop(next);
                for obj in objects {
                    assert_eq!(obj.gc_generation(), GC_UNTRACKED);
                    assert!(!obj.is_gc_tracked());
                }
            });
        }
    }

    #[cfg(feature = "threading")]
    #[test]
    fn automatic_gc_request_stays_with_allocating_interpreter() {
        let first = crate::Interpreter::without_stdlib(Default::default());
        let second = crate::Interpreter::without_stdlib(Default::default());
        first.enter(|vm| vm.state.gc.scheduled.store(0, Ordering::Relaxed));
        second.enter(|vm| vm.state.gc.scheduled.store(0, Ordering::Relaxed));
        first.enter(|vm| {
            // Setting the count makes crossing the threshold deterministic
            // without depending on what the interpreter has allocated.
            let gc = &vm.state.gc;
            gc.set_threshold(1, None, None);
            gc.lists.counts[0].store(1, Ordering::Relaxed);
            assert!(!gc.maybe_collect());
            assert_eq!(gc.scheduled.load(Ordering::Relaxed), 0);
            gc.lists.counts[0].store(2, Ordering::Relaxed);
            assert!(!gc.maybe_collect());
        });
        second.enter(|vm| {
            assert_eq!(vm.state.gc.scheduled.load(Ordering::Relaxed), 0);
            vm.state.gc.run_scheduled();
        });
        first.enter(|vm| {
            assert_eq!(vm.state.gc.scheduled.swap(0, Ordering::Relaxed), COLLECT);
        });
    }

    #[cfg(feature = "threading")]
    #[test]
    fn automatic_gc_request_survives_busy_collector() {
        let state = interpreter_state();
        let _guard = state.lists.collecting.lock();
        state.scheduled.store(COLLECT, Ordering::Relaxed);
        state.collect(0);
        assert_eq!(state.scheduled.load(Ordering::Relaxed), COLLECT);
        assert!(!state.work_ready());

        state.disable();
        state.collect(0);
        assert_eq!(state.scheduled.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn release_count_does_not_wrap_during_reset() {
        use std::sync::Barrier;

        let count = AtomicUsize::new(1);
        let start = Barrier::new(3);
        let finish = Barrier::new(3);
        let mut underflows = 0;
        std::thread::scope(|scope| {
            for reset in [false, true] {
                let (count, start, finish) = (&count, &start, &finish);
                scope.spawn(move || {
                    for _ in 0..10_000 {
                        start.wait();
                        if reset {
                            count.store(0, Ordering::Relaxed);
                        } else {
                            release_count(count);
                        }
                        finish.wait();
                    }
                });
            }
            for _ in 0..10_000 {
                count.store(1, Ordering::Relaxed);
                start.wait();
                finish.wait();
                underflows += usize::from(count.load(Ordering::Relaxed) > 1);
            }
        });
        assert_eq!(underflows, 0);
    }

    #[test]
    fn survivor_promotion_handles_mixed_and_stale_generations() {
        // No other interpreter's collection reaches these lists.
        let interpreter = interpreter_state();
        let state = interpreter.lists;
        let ctx = crate::vm::Context::genesis();
        let objects: Vec<PyObjectRef> = (0..600)
            .map(|_| {
                let obj: PyObjectRef = ctx.new_list(Vec::new()).into();
                unsafe { state.track_object(NonNull::from(obj.as_ref())) };
                obj
            })
            .collect();
        let objects = &objects[..];

        // More than one batch, with survivors initially in all three generations.
        state.promote_survivors(0, &objects[..200]);
        state.promote_survivors(1, &objects[..100]);
        assert_eq!(state.get_count(), (400, 100, 100));

        // Finalizers or another thread may freeze/untrack a survivor after the
        // collection took its snapshot, but before promotion acquires the locks.
        {
            let frozen = NonNull::from(objects[250].as_ref());
            let mut young = state.generation_lists[0].write();
            let mut permanent = state.permanent_list.write();
            unsafe { young.remove(frozen) }.expect("not promoted yet");
            permanent.push_front(frozen);
            objects[250].set_gc_generation(GC_PERMANENT);
            state.permanent_count.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { untrack_object(NonNull::from(objects[500].as_ref())) };
        // Counts are advisory and may have been reset by an earlier collection.
        state.counts[0].store(0, Ordering::Relaxed);

        state.promote_survivors(2, objects);
        assert_eq!(state.get_count(), (0, 0, 598));
        assert_eq!(state.get_freeze_count(), 1);
        for (index, obj) in objects.iter().enumerate() {
            let expected = match index {
                250 => GC_PERMANENT,
                500 => GC_UNTRACKED,
                _ => 2,
            };
            assert_eq!(obj.gc_generation(), expected);
        }
        assert_eq!(state.generation_lists[0].read().iter().count(), 0);
        assert_eq!(state.generation_lists[1].read().iter().count(), 0);
        assert_eq!(state.generation_lists[2].read().iter().count(), 598);
        // Each node must occur exactly once, with its intrusive links intact.
        let promoted: GcSet<_> = state.generation_lists[2]
            .read()
            .iter()
            .map(NonNull::from)
            .collect();
        for obj in objects.iter().filter(|obj| obj.gc_generation() == 2) {
            assert!(promoted.contains(&NonNull::from(obj.as_ref())));
        }
    }
}
