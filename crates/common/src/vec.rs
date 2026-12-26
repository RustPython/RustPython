//! Fallible `Vec` allocation.

use alloc::vec::Vec;

/// `vec![0; len]` that returns `None` when the allocation fails, instead of
/// aborting the process.
///
/// The bytes are left for the allocator to zero, so a large request costs no
/// more than the pages that are actually written to.
#[must_use]
pub fn try_zeroed(len: usize) -> Option<Vec<u8>> {
    if len == 0 {
        return Some(Vec::new());
    }
    let layout = core::alloc::Layout::array::<u8>(len).ok()?;
    // SAFETY: `len` is not zero, so neither is the layout's size.
    let ptr = unsafe { alloc::alloc::alloc_zeroed(layout) };
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `ptr` was just allocated by the global allocator for exactly
    // this many bytes, and every one of them is initialized to zero.
    Some(unsafe { Vec::from_raw_parts(ptr, len, len) })
}
