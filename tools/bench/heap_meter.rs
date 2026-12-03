use serde::Serialize;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

struct Meter;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static ALLOCATION_CALLS: AtomicUsize = AtomicUsize::new(0);

// SAFETY: Each operation forwards its original pointer and layout to System.
// The meter tracks requested sizes. It never uses the pointers itself.
unsafe impl GlobalAlloc for Meter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: The caller guarantees a valid layout.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            allocated(layout.size());
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: The caller guarantees a valid layout.
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            allocated(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Relaxed);
        // SAFETY: The caller owns an allocation previously made with this layout.
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, old: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: The caller owns the old allocation and supplies a valid new size.
        let ptr = unsafe { System.realloc(ptr, old, new_size) };
        if !ptr.is_null() {
            ALLOCATION_CALLS.fetch_add(1, Relaxed);
            if new_size >= old.size() {
                grow_live(new_size - old.size());
            } else {
                LIVE.fetch_sub(old.size() - new_size, Relaxed);
            }
        }
        ptr
    }
}

#[global_allocator]
static ALLOCATOR: Meter = Meter;

fn allocated(bytes: usize) {
    ALLOCATION_CALLS.fetch_add(1, Relaxed);
    grow_live(bytes);
}

fn grow_live(bytes: usize) {
    PEAK.fetch_max(LIVE.fetch_add(bytes, Relaxed) + bytes, Relaxed);
}

#[derive(Serialize)]
pub struct Cost {
    pub elapsed_ns: u64,
    pub live_before: usize,
    pub live_after: usize,
    pub peak: usize,
    pub allocation_calls: usize,
}

pub fn measure<T>(op: impl FnOnce() -> T) -> (T, Cost) {
    let live_before = LIVE.load(Relaxed);
    let calls_before = ALLOCATION_CALLS.load(Relaxed);
    PEAK.store(live_before, Relaxed);
    let start = Instant::now();
    let result = op();
    let elapsed_ns = start.elapsed().as_nanos() as u64;
    let live_after = LIVE.load(Relaxed);
    let peak = PEAK.load(Relaxed);
    (
        result,
        Cost {
            elapsed_ns,
            live_before,
            live_after,
            peak,
            allocation_calls: ALLOCATION_CALLS.load(Relaxed) - calls_before,
        },
    )
}
