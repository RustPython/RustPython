//! Values that each interpreter creates for itself.

use crate::{
    PyObject, VirtualMachine,
    common::lock::PyMutex,
    object::{PyThreadingConstraint, Traverse, TraverseFn},
};
use alloc::boxed::Box;
use core::{
    any::Any,
    marker::PhantomData,
    sync::atomic::{AtomicPtr, AtomicU32, Ordering},
};

/// Bucket `k` holds `2^k` slots. 32 buckets cover every `u32` index.
const BUCKETS: usize = 32;

/// An append-only table: a read of an existing slot is atomic loads only. A
/// missing bucket is allocated under `grow` and never moved or freed until the
/// table drops.
pub(crate) struct SegmentedTable<T> {
    buckets: [AtomicPtr<T>; BUCKETS],
    grow: PyMutex<()>,
}

impl<T> Default for SegmentedTable<T> {
    fn default() -> Self {
        Self {
            buckets: [const { AtomicPtr::new(core::ptr::null_mut()) }; BUCKETS],
            grow: PyMutex::new(()),
        }
    }
}

impl<T> Drop for SegmentedTable<T> {
    fn drop(&mut self) {
        for (bucket, cell) in self.buckets.iter_mut().enumerate() {
            let ptr = *cell.get_mut();
            if !ptr.is_null() {
                // SAFETY: `get_slow` allocated this bucket with `Box::into_raw`
                // of this length, and no other owner remains.
                drop(unsafe {
                    Box::from_raw(core::ptr::slice_from_raw_parts_mut(ptr, 1 << bucket))
                });
            }
        }
    }
}

impl<T: Default> SegmentedTable<T> {
    /// Existing slots are lock-free.
    #[inline]
    pub(crate) fn get(&self, index: usize) -> &T {
        let n = index + 1;
        let bucket = (usize::BITS - n.leading_zeros() - 1) as usize;
        let offset = n - (1 << bucket);
        let ptr = self.buckets[bucket].load(Ordering::Acquire);
        if ptr.is_null() {
            return self.get_slow(bucket, offset);
        }
        // SAFETY: the bucket is never freed until the table drops.
        unsafe { &*ptr.add(offset) }
    }

    #[cold]
    fn get_slow(&self, bucket: usize, offset: usize) -> &T {
        let _guard = self.grow.lock();
        let mut ptr = self.buckets[bucket].load(Ordering::Acquire);
        if ptr.is_null() {
            let len = 1 << bucket;
            let mut entries = Vec::with_capacity(len);
            entries.resize_with(len, T::default);
            ptr = Box::into_raw(entries.into_boxed_slice()) as *mut T;
            self.buckets[bucket].store(ptr, Ordering::Release);
        }
        // SAFETY: the bucket is never freed until the table drops.
        unsafe { &*ptr.add(offset) }
    }

    /// The allocated slots with their indices, in order.
    pub(crate) fn iter(&self) -> impl DoubleEndedIterator<Item = (usize, &T)> {
        self.buckets.iter().enumerate().flat_map(|(bucket, cell)| {
            let ptr = cell.load(Ordering::Acquire);
            let len = 1 << bucket;
            let slots = if ptr.is_null() {
                &[]
            } else {
                // SAFETY: the bucket is never freed until the table drops.
                unsafe { core::slice::from_raw_parts(ptr, len) }
            };
            slots
                .iter()
                .enumerate()
                .map(move |(offset, slot)| (len - 1 + offset, slot))
        })
    }
}

/// A value of any [`InterpreterCell`].
pub(crate) trait CellValue: Any + Traverse + PyThreadingConstraint {}

impl<T: Any + Traverse + PyThreadingConstraint> CellValue for T {}

/// What one interpreter keeps in every [`InterpreterCell`].
#[derive(Default)]
pub(crate) struct InterpreterCells(SegmentedTable<PyMutex<Option<Box<dyn CellValue>>>>);

impl InterpreterCells {
    /// Empty every cell. One that is used again gets a new value.
    pub(crate) fn clear(&self) {
        for (_, cell) in self.0.iter() {
            // Drop the value once the lock is released: that can run Python.
            let value = cell.lock().take();
            drop(value);
        }
    }

    /// Visit the objects that the values refer to.
    pub(crate) fn traverse(&self, tracer_fn: &mut TraverseFn<'_>) {
        for (_, cell) in self.0.iter() {
            if let Some(value) = &*cell.lock() {
                value.traverse(tracer_fn);
            }
        }
    }

    /// Empty the cells whose value refers to an object that `is_dead`. The
    /// caller drops the values, which can run Python.
    pub(crate) fn take_dead(&self, is_dead: impl Fn(&PyObject) -> bool) -> Vec<Box<dyn CellValue>> {
        self.0
            .iter()
            .filter_map(|(_, cell)| {
                cell.lock().take_if(|value| {
                    let mut dead = false;
                    value.traverse(&mut |obj| dead |= is_dead(obj));
                    dead
                })
            })
            .collect()
    }
}

/// A static that holds a separate value for each interpreter: a type or another
/// object that belongs to the interpreter it was created in.
///
/// An interpreter's values are dropped when it is finalized.
pub struct InterpreterCell<T> {
    /// 1-based index into [`InterpreterCells`], or 0 before the first use.
    index: AtomicU32,
    _value: PhantomData<fn() -> T>,
}

impl<T> InterpreterCell<T> {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            index: AtomicU32::new(0),
            _value: PhantomData,
        }
    }

    fn index(&self) -> usize {
        static NEXT_INDEX: AtomicU32 = AtomicU32::new(1);

        let mut index = self.index.load(Ordering::Relaxed);
        if index == 0 {
            let new = NEXT_INDEX.fetch_add(1, Ordering::Relaxed);
            index = match self
                .index
                .compare_exchange(0, new, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => new,
                Err(current) => current,
            };
        }
        (index - 1) as usize
    }
}

impl<T> Default for InterpreterCell<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Clone + Traverse + PyThreadingConstraint + 'static> InterpreterCell<T> {
    /// The value of the interpreter running now, created by `init` if there is
    /// none. `init` runs unlocked, since it can run Python code; if threads race
    /// here, all of them get the value stored first.
    pub fn get_or_init(&self, vm: &VirtualMachine, init: impl FnOnce() -> T) -> T {
        let cell = vm.state.cells.0.get(self.index());
        let get = |value: &dyn CellValue| {
            (value as &dyn Any)
                .downcast_ref::<T>()
                .expect("an index belongs to one cell")
                .clone()
        };
        if let Some(value) = &*cell.lock() {
            return get(&**value);
        }
        // Dropped after the lock if another thread was first.
        let mut new: Option<Box<dyn CellValue>> = Some(Box::new(init()));
        let mut cell = cell.lock();
        if cell.is_none() {
            *cell = new.take();
        }
        get(&**cell.as_ref().expect("the cell was just filled"))
    }
}
