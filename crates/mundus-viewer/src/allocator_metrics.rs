//! Process-wide requested bytes routed through Rust's System allocator.
#![deny(unsafe_op_in_unsafe_fn)]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};

static LIVE_REQUESTED_BYTES: AtomicUsize = AtomicUsize::new(0);

#[cfg(not(feature = "tracy"))]
#[global_allocator]
static ALLOCATOR: MeasuredSystem<'static> = MeasuredSystem(&LIVE_REQUESTED_BYTES);

#[cfg(feature = "tracy")]
#[global_allocator]
static ALLOCATOR: tracy_client::ProfiledAllocator<MeasuredSystem<'static>> =
    tracy_client::ProfiledAllocator::new(MeasuredSystem(&LIVE_REQUESTED_BYTES), 28);

pub(crate) fn live_requested_bytes() -> usize {
    LIVE_REQUESTED_BYTES.load(Relaxed)
}

struct MeasuredSystem<'a>(&'a AtomicUsize);

impl MeasuredSystem<'_> {
    fn record_result(&self, result: *mut u8, old_size: usize, new_size: usize) -> *mut u8 {
        if !result.is_null() {
            // One update also covers shrinking or growing in place.
            self.0.fetch_add(new_size.wrapping_sub(old_size), Relaxed);
        }
        result
    }
}

// SAFETY: Every operation forwards the caller's original pointer, sizes and layout to System.
// Accounting uses only nonallocating atomics and never accesses the allocation itself.
unsafe impl GlobalAlloc for MeasuredSystem<'_> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: The caller supplies a valid, nonzero allocation layout.
        self.record_result(unsafe { System.alloc(layout) }, 0, layout.size())
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: Same layout contract as alloc. System initializes the returned memory.
        self.record_result(unsafe { System.alloc_zeroed(layout) }, 0, layout.size())
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        self.0.fetch_sub(layout.size(), Relaxed);
        // SAFETY: The caller transfers a live System allocation with its original layout.
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: The caller owns ptr with this layout and supplies a valid nonzero new size.
        let result = unsafe { System.realloc(ptr, layout, new_size) };
        self.record_result(result, layout.size(), new_size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_successful_allocations_and_realloc_deltas() {
        let bytes = AtomicUsize::new(0);
        let allocator = MeasuredSystem(&bytes);
        let live = || bytes.load(Relaxed);
        let layout = |n| Layout::from_size_align(n, 16).unwrap();

        // SAFETY: Requests have nonzero valid sizes. Only nonnull pointers are accessed,
        // within their live allocation, and each final allocation is freed with its own layout.
        unsafe {
            let p = allocator.alloc(layout(32));
            assert!(!p.is_null());
            p.write(17);
            let zero = allocator.alloc_zeroed(layout(8));
            assert!(!zero.is_null());
            assert_eq!(*zero.cast::<u64>(), 0);
            assert_eq!(live(), 40);

            // Exercise the accounting path for a failed realloc without forcing real OOM.
            assert!(
                allocator
                    .record_result(std::ptr::null_mut(), 32, 128)
                    .is_null()
            );
            assert_eq!(live(), 40);
            let grown = allocator.realloc(p, layout(32), 96);
            assert!(!grown.is_null());
            assert_eq!(grown.read(), 17);
            assert_eq!(live(), 104);
            let shrunk = allocator.realloc(grown, layout(96), 16);
            assert!(!shrunk.is_null());
            assert_eq!(shrunk.read(), 17);
            assert_eq!(live(), 24);

            allocator.dealloc(shrunk, layout(16));
            allocator.dealloc(zero, layout(8));
            assert_eq!(live(), 0);
        }
    }
}
