//! Windows-only diagnostic. Addresses are identities and are never dereferenced.

use std::{
    ffi::c_void,
    fs::File,
    io::{self, BufWriter, Write},
    path::Path,
    ptr,
    sync::{
        OnceLock,
        atomic::{
            AtomicUsize,
            Ordering::{Acquire, Relaxed, Release},
        },
    },
};

use wgpu::hal::vulkan::memory_probe_now_ns;

const SIZES: [usize; 2] = [622_592, 1_245_184];
const STACK_LIMIT: usize = 32;
const CAPACITY: usize = 16_384;
const CLOSED: usize = 1 << (usize::BITS - 1);

pub(super) type SelectedHeap = EventLog<CAPACITY>;
pub(super) static SELECTED_HEAP: SelectedHeap = EventLog::with_cursor(CLOSED);

pub(crate) fn start_selected_heap() {
    // The clock's internal OnceLock must already be initialized before any
    // allocator operation can reserve a slot on any thread.
    let _ = memory_probe_now_ns();
    SELECTED_HEAP.cursor.store(0, Release);
}

// ABI audited against windows-sys 0.61.2 Win32.Diagnostics.Debug and Win32.Threading.
#[link(name = "kernel32")]
unsafe extern "system" {
    fn RtlCaptureStackBackTrace(
        frames_to_skip: u32,
        frames_to_capture: u32,
        backtrace: *mut *mut c_void,
        backtrace_hash: *mut u32,
    ) -> u16;
    fn GetCurrentThreadId() -> u32;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Operation {
    Alloc,
    AllocZeroed,
    Realloc,
    Dealloc,
}

impl Operation {
    fn name(self) -> &'static str {
        match self {
            Self::Alloc => "alloc",
            Self::AllocZeroed => "alloc_zeroed",
            Self::Realloc => "realloc",
            Self::Dealloc => "dealloc",
        }
    }
}

struct Event {
    operation: Operation,
    before_ns: u64,
    after_ns: u64,
    thread_id: u32,
    old_size: usize,
    new_size: usize,
    old_address: usize,
    new_address: usize,
    depth: u16,
    stack: [usize; STACK_LIMIT],
}

impl Event {
    fn outcome(&self) -> &'static str {
        if self.operation == Operation::Dealloc || self.new_address != 0 {
            "ok"
        } else {
            "failed"
        }
    }

    fn write(&self, writer: &mut impl Write, seq: usize) -> io::Result<()> {
        write!(
            writer,
            "{seq},{},{},{},{},{},{},{},{:#x},{:#x},{},",
            self.before_ns,
            self.after_ns,
            self.thread_id,
            self.operation.name(),
            self.outcome(),
            self.old_size,
            self.new_size,
            self.old_address,
            self.new_address,
            self.depth,
        )?;
        let mut delimiter = "";
        for pc in &self.stack[..usize::from(self.depth)] {
            write!(writer, "{delimiter}{pc:#x}")?;
            delimiter = "|";
        }
        writeln!(writer)
    }
}

pub(super) struct Attempt<'a> {
    slot: &'a OnceLock<Event>,
    event: Event,
}

impl Attempt<'_> {
    pub(super) fn finish(mut self, new_address: usize) {
        self.event.after_ns = memory_probe_now_ns();
        self.event.new_address = new_address;
        // Only the original reserving thread can write this slot. The terminal
        // reader uses get(), so OnceLock has no competing writers or waiters.
        let _ = self.slot.set(self.event);
    }
}

pub(super) struct EventLog<const N: usize> {
    cursor: AtomicUsize,
    events: [OnceLock<Event>; N],
}

impl<const N: usize> EventLog<N> {
    const fn with_cursor(cursor: usize) -> Self {
        Self {
            cursor: AtomicUsize::new(cursor),
            events: [const { OnceLock::new() }; N],
        }
    }

    fn reserve(&self) -> Option<usize> {
        let seq = self
            .cursor
            .fetch_update(Acquire, Relaxed, |cursor| {
                (cursor < CLOSED - 1).then(|| cursor + 1)
            })
            .ok()?;
        (seq < N).then_some(seq)
    }

    fn close(&self) -> usize {
        self.cursor.fetch_or(CLOSED, Relaxed) & !CLOSED
    }

    pub(super) fn begin(
        &self,
        operation: Operation,
        old_size: usize,
        new_size: usize,
        old_address: usize,
    ) -> Option<Attempt<'_>> {
        if !SIZES.contains(&old_size) && !SIZES.contains(&new_size) {
            return None;
        }
        let slot = &self.events[self.reserve()?];
        let (stack, depth) = capture_stack();
        // SAFETY: The call has no arguments or preconditions.
        let thread_id = unsafe { GetCurrentThreadId() };
        Some(Attempt {
            slot,
            event: Event {
                operation,
                before_ns: memory_probe_now_ns(),
                after_ns: 0,
                thread_id,
                old_size,
                new_size,
                old_address,
                new_address: 0,
                depth,
                stack,
            },
        })
    }

    fn write_events(&self, writer: &mut impl Write, reserved: usize) -> io::Result<(usize, usize)> {
        writeln!(
            writer,
            "seq,before_ns,after_ns,thread_id,operation,outcome,old_size,new_size,old_address,new_address,stack_depth,stack"
        )?;
        let mut completed = 0;
        let mut zero_depth = 0;
        for (seq, slot) in self.events.iter().take(reserved).enumerate() {
            if let Some(event) = slot.get() {
                event.write(writer, seq)?;
                completed += 1;
                zero_depth += usize::from(event.depth == 0);
            }
        }
        Ok((completed, zero_depth))
    }
}

#[inline(never)]
fn capture_stack() -> ([usize; STACK_LIMIT], u16) {
    let mut pcs = [ptr::null_mut(); STACK_LIMIT];
    // SAFETY: The initialized local array has exactly STACK_LIMIT writable
    // pointer elements. The optional hash destination is null. We only treat
    // returned pointers as addresses, and clamp the reported prefix length.
    let depth = unsafe {
        RtlCaptureStackBackTrace(0, STACK_LIMIT as u32, pcs.as_mut_ptr(), ptr::null_mut())
    };
    (pcs.map(|pc| pc.addr()), depth.min(STACK_LIMIT as u16))
}

pub(crate) fn flush_selected_heap(directory: &Path, recorded_rows: u64) -> io::Result<()> {
    let cutoff_before_ns = memory_probe_now_ns();
    let reserved = SELECTED_HEAP.close();
    let cutoff_after_ns = memory_probe_now_ns();
    let mut events = BufWriter::new(File::create(directory.join("heap_selected_events.csv"))?);
    let dump_before_ns = memory_probe_now_ns();
    let (completed, zero_depth) = SELECTED_HEAP.write_events(&mut events, reserved)?;
    events.flush()?;
    let dump_after_ns = memory_probe_now_ns();
    let summary = serde_json::json!({
        "capacity": CAPACITY,
        "stack_limit": STACK_LIMIT,
        "selected_sizes": SIZES,
        "reserved": reserved,
        "completed": completed,
        "overflow": reserved.saturating_sub(CAPACITY),
        "incomplete": reserved.min(CAPACITY) - completed,
        "zero_depth": zero_depth,
        "cutoff_before_ns": cutoff_before_ns,
        "cutoff_after_ns": cutoff_after_ns,
        "dump_before_ns": dump_before_ns,
        "dump_after_ns": dump_after_ns,
        "recorded_rows": recorded_rows,
    });
    let mut file = BufWriter::new(File::create(directory.join("heap_selected_summary.json"))?);
    serde_json::to_writer_pretty(&mut file, &summary).map_err(io::Error::other)?;
    writeln!(file)?;
    file.flush()
}

#[cfg(test)]
mod tests {
    use std::alloc::{GlobalAlloc, Layout};

    use super::*;
    use crate::allocator_metrics::MeasuredSystem;

    #[test]
    fn captures_real_system_realloc_and_selected_exits() {
        static TEST_HEAP: SelectedHeap = EventLog::with_cursor(0);
        let _ = memory_probe_now_ns();
        let allocator = MeasuredSystem {
            selected_heap: Some(&TEST_HEAP),
            ..MeasuredSystem::new()
        };
        let layout = |n| Layout::from_size_align(n, 16).unwrap();
        let [old_size, new_size] = SIZES;
        let outside = 524_288;

        // SAFETY: Layouts are valid, nonzero and preserved across successful
        // allocations. Only live nonnull allocations are read or transferred.
        let (old, grown, shrunk, zero) = unsafe {
            let old = allocator.alloc(layout(old_size));
            assert!(!old.is_null());
            old.write(23);
            let old_address = old.addr();
            let grown = allocator.realloc(old, layout(old_size), new_size);
            assert!(!grown.is_null());
            let grown_address = grown.addr();
            let shrunk = allocator.realloc(grown, layout(new_size), outside);
            assert!(!shrunk.is_null());
            assert_eq!(shrunk.read(), 23);
            let shrunk_address = shrunk.addr();
            allocator.dealloc(shrunk, layout(outside));

            let zero = allocator.alloc_zeroed(layout(old_size));
            assert!(!zero.is_null());
            assert_eq!(zero.read(), 0);
            let zero_address = zero.addr();
            allocator.dealloc(zero, layout(old_size));
            (old_address, grown_address, shrunk_address, zero_address)
        };
        assert_eq!(allocator.live.load(Relaxed), 0);
        assert_eq!(TEST_HEAP.close(), 5);
        for (slot, (operation, from_size, to_size, from, to)) in TEST_HEAP.events.iter().zip([
            (Operation::Alloc, 0, old_size, 0, old),
            (Operation::Realloc, old_size, new_size, old, grown),
            (Operation::Realloc, new_size, outside, grown, shrunk),
            (Operation::AllocZeroed, 0, old_size, 0, zero),
            (Operation::Dealloc, old_size, 0, zero, 0),
        ]) {
            let event = slot.get().unwrap();
            assert_eq!(
                (event.operation, event.old_size, event.new_size),
                (operation, from_size, to_size)
            );
            assert_eq!((event.old_address, event.new_address), (from, to));
            assert_eq!(event.outcome(), "ok");
            assert!(event.before_ns <= event.after_ns && event.thread_id != 0);
            assert!((1..=STACK_LIMIT as u16).contains(&event.depth));
            assert!(
                event.stack[..usize::from(event.depth)]
                    .iter()
                    .all(|&pc| pc != 0)
            );
        }
    }

    #[test]
    fn accounts_incomplete_overflow_and_closed_slots_without_waiting() {
        let _ = memory_probe_now_ns();
        let trace = EventLog::<2>::with_cursor(0);
        let [old, new] = SIZES;
        assert!(trace.begin(Operation::Alloc, 0, old - 1, 0).is_none());
        let in_flight = trace.begin(Operation::Alloc, 0, old, 0).unwrap();
        trace
            .begin(Operation::Realloc, old, new, 0x1234)
            .unwrap()
            .finish(0);
        assert!(trace.begin(Operation::Dealloc, old, 0, 0x1234).is_none());
        let reserved = trace.close();
        assert_eq!(reserved, 3);
        assert!(trace.begin(Operation::Alloc, 0, old, 0).is_none());
        assert_eq!(trace.close(), reserved);

        let mut csv = Vec::new();
        let (complete, zero_depth) = trace.write_events(&mut csv, reserved).unwrap();
        assert_eq!((complete, zero_depth), (1, 0));
        assert_eq!(reserved.min(2) - complete, 1);
        assert_eq!(reserved.saturating_sub(2), 1);
        let csv = std::str::from_utf8(&csv).unwrap();
        let row = csv.lines().nth(1).unwrap();
        assert!(row.starts_with("1,"));
        assert!(row.contains(",realloc,failed,622592,1245184,0x1234,0x0,"));
        assert_eq!(csv.lines().count(), 2);

        // An in-flight reservation may finish after the reader has skipped it.
        in_flight.finish(0x5678);
        assert_eq!(trace.events[0].get().unwrap().new_address, 0x5678);
    }
}
