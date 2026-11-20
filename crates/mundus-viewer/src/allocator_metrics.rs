//! Process-wide requested bytes routed through Rust's System allocator.
#![deny(unsafe_op_in_unsafe_fn)]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};

#[cfg(all(feature = "allocator-selected-stacks", target_os = "windows"))]
mod selected_heap;
#[cfg(all(feature = "allocator-selected-stacks", target_os = "windows"))]
use selected_heap::{Operation, SELECTED_HEAP, SelectedHeap};
#[cfg(all(feature = "allocator-selected-stacks", target_os = "windows"))]
pub(crate) use selected_heap::{flush_selected_heap, start_selected_heap};

#[global_allocator]
static ALLOCATOR: MeasuredSystem = MeasuredSystem {
    #[cfg(all(feature = "allocator-selected-stacks", target_os = "windows"))]
    selected_heap: Some(&SELECTED_HEAP),
    ..MeasuredSystem::new()
};

pub(crate) fn live_requested_bytes() -> usize {
    ALLOCATOR.live.load(Relaxed)
}

#[cfg(all(feature = "allocator-size-buckets", target_os = "windows"))]
pub(crate) fn live_size_buckets() -> [(usize, usize); usize::BITS as usize] {
    ALLOCATOR.size_buckets()
}

struct MeasuredSystem {
    live: AtomicUsize,
    #[cfg(feature = "allocator-size-buckets")]
    buckets: [SizeBucket; usize::BITS as usize],
    #[cfg(all(feature = "allocator-selected-stacks", target_os = "windows"))]
    selected_heap: Option<&'static SelectedHeap>,
}

impl MeasuredSystem {
    const fn new() -> Self {
        Self {
            live: AtomicUsize::new(0),
            #[cfg(feature = "allocator-size-buckets")]
            buckets: [const { SizeBucket::new() }; usize::BITS as usize],
            #[cfg(all(feature = "allocator-selected-stacks", target_os = "windows"))]
            selected_heap: None,
        }
    }

    #[cfg(all(feature = "allocator-size-buckets", any(target_os = "windows", test)))]
    fn size_buckets(&self) -> [(usize, usize); usize::BITS as usize] {
        // Independent relaxed loads, in ascending size class and bytes-before-count order.
        std::array::from_fn(|i| {
            let bucket = &self.buckets[i];
            (bucket.bytes.load(Relaxed), bucket.requests.load(Relaxed))
        })
    }

    fn record_result(&self, result: *mut u8, old_size: usize, new_size: usize) -> *mut u8 {
        if !result.is_null() {
            // One update also covers shrinking or growing in place.
            self.live
                .fetch_add(new_size.wrapping_sub(old_size), Relaxed);
            #[cfg(feature = "allocator-size-buckets")]
            self.change_size_bucket(old_size, new_size);
        }
        result
    }

    #[cfg(feature = "allocator-size-buckets")]
    fn change_size_bucket(&self, old_size: usize, new_size: usize) {
        let new_index = new_size.ilog2() as usize;
        if old_size != 0 {
            let old_index = old_size.ilog2() as usize;
            if old_index == new_index {
                self.buckets[new_index]
                    .bytes
                    .fetch_add(new_size.wrapping_sub(old_size), Relaxed);
                return;
            }
            self.buckets[old_index].remove(old_size);
        }
        let bucket = &self.buckets[new_index];
        bucket.bytes.fetch_add(new_size, Relaxed);
        bucket.requests.fetch_add(1, Relaxed);
    }
}

#[cfg(feature = "allocator-size-buckets")]
struct SizeBucket {
    bytes: AtomicUsize,
    requests: AtomicUsize,
}

#[cfg(feature = "allocator-size-buckets")]
impl SizeBucket {
    const fn new() -> Self {
        Self {
            bytes: AtomicUsize::new(0),
            requests: AtomicUsize::new(0),
        }
    }

    fn remove(&self, size: usize) {
        self.bytes.fetch_sub(size, Relaxed);
        self.requests.fetch_sub(1, Relaxed);
    }
}

// SAFETY: Every operation forwards the caller's original pointer, sizes and layout to System.
// Accounting and selected address capture never access the allocation itself.
unsafe impl GlobalAlloc for MeasuredSystem {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        #[cfg(all(feature = "allocator-selected-stacks", target_os = "windows"))]
        let attempt = self
            .selected_heap
            .and_then(|log| log.begin(Operation::Alloc, 0, layout.size(), 0));
        // SAFETY: The caller supplies a valid, nonzero allocation layout.
        let result = self.record_result(unsafe { System.alloc(layout) }, 0, layout.size());
        #[cfg(all(feature = "allocator-selected-stacks", target_os = "windows"))]
        if let Some(attempt) = attempt {
            attempt.finish(result.addr());
        }
        result
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        #[cfg(all(feature = "allocator-selected-stacks", target_os = "windows"))]
        let attempt = self
            .selected_heap
            .and_then(|log| log.begin(Operation::AllocZeroed, 0, layout.size(), 0));
        // SAFETY: Same layout contract as alloc. System initializes the returned memory.
        let result = self.record_result(unsafe { System.alloc_zeroed(layout) }, 0, layout.size());
        #[cfg(all(feature = "allocator-selected-stacks", target_os = "windows"))]
        if let Some(attempt) = attempt {
            attempt.finish(result.addr());
        }
        result
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        #[cfg(all(feature = "allocator-selected-stacks", target_os = "windows"))]
        let attempt = self
            .selected_heap
            .and_then(|log| log.begin(Operation::Dealloc, layout.size(), 0, ptr.addr()));
        self.live.fetch_sub(layout.size(), Relaxed);
        #[cfg(feature = "allocator-size-buckets")]
        self.buckets[layout.size().ilog2() as usize].remove(layout.size());
        // SAFETY: The caller transfers a live System allocation with its original layout.
        unsafe { System.dealloc(ptr, layout) };
        #[cfg(all(feature = "allocator-selected-stacks", target_os = "windows"))]
        if let Some(attempt) = attempt {
            attempt.finish(0);
        }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        #[cfg(all(feature = "allocator-selected-stacks", target_os = "windows"))]
        let attempt = self
            .selected_heap
            .and_then(|log| log.begin(Operation::Realloc, layout.size(), new_size, ptr.addr()));
        // SAFETY: The caller owns ptr with this layout and supplies a valid nonzero new size.
        let result = unsafe { System.realloc(ptr, layout, new_size) };
        let result = self.record_result(result, layout.size(), new_size);
        #[cfg(all(feature = "allocator-selected-stacks", target_os = "windows"))]
        if let Some(attempt) = attempt {
            attempt.finish(result.addr());
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_successful_allocations_and_realloc_deltas() {
        let allocator = MeasuredSystem::new();
        let live = || allocator.live.load(Relaxed);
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

    #[cfg(feature = "allocator-size-buckets")]
    #[test]
    fn counts_requested_bytes_and_live_requests_across_size_classes() {
        let allocator = MeasuredSystem::new();
        let layout = |n| Layout::from_size_align(n, 16).unwrap();
        let check = |total, expected: &[(usize, usize, usize)]| {
            let mut by_class = [(0, 0); usize::BITS as usize];
            for &(class, bytes, requests) in expected {
                by_class[class] = (bytes, requests);
            }
            let actual = allocator.size_buckets();
            assert_eq!(actual, by_class);
            assert_eq!(allocator.live.load(Relaxed), total);
            assert_eq!(actual.iter().map(|&(bytes, _)| bytes).sum::<usize>(), total);
        };

        // SAFETY: Every request has a valid nonzero size. Resize and free use
        // the last successful layout and only touch live nonnull pointers.
        unsafe {
            let one = allocator.alloc(layout(1));
            let seven = allocator.alloc_zeroed(layout(7));
            let eight = allocator.alloc(layout(8));
            assert!(!one.is_null() && !seven.is_null() && !eight.is_null());
            assert_eq!(seven.read(), 0);
            check(16, &[(0, 1, 1), (2, 7, 1), (3, 8, 1)]);

            // Failure leaves both the scalar and the source buckets untouched.
            for (old, new) in [(0, 64), (7, 8), (8, 15)] {
                assert!(
                    allocator
                        .record_result(std::ptr::null_mut(), old, new)
                        .is_null()
                );
            }
            check(16, &[(0, 1, 1), (2, 7, 1), (3, 8, 1)]);

            let four = allocator.realloc(seven, layout(7), 4);
            let fifteen = allocator.realloc(eight, layout(8), 15);
            assert!(!four.is_null() && !fifteen.is_null());
            check(20, &[(0, 1, 1), (2, 4, 1), (3, 15, 1)]);

            let eight = allocator.realloc(four, layout(4), 8);
            assert!(!eight.is_null());
            check(24, &[(0, 1, 1), (3, 23, 2)]);
            let sixteen = allocator.realloc(fifteen, layout(15), 16);
            assert!(!sixteen.is_null());
            check(25, &[(0, 1, 1), (3, 8, 1), (4, 16, 1)]);
            let seven = allocator.realloc(sixteen, layout(16), 7);
            assert!(!seven.is_null());
            check(16, &[(0, 1, 1), (2, 7, 1), (3, 8, 1)]);

            allocator.dealloc(one, layout(1));
            allocator.dealloc(seven, layout(7));
            allocator.dealloc(eight, layout(8));
            check(0, &[]);
        }
    }
}
