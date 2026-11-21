use std::time::{Duration, Instant};

/// Measures resumable work charged to one frame. An indivisible first
/// operation may overrun so a positive allowance always permits progress.
pub(crate) struct FrameBudget<Clock> {
    clock: Clock,
    pub(crate) limit: Duration,
    pub(crate) spent: Duration,
    pub(crate) completed: usize,
}

impl<Clock: FnMut() -> Instant> FrameBudget<Clock> {
    pub(crate) fn new(limit: Duration, clock: Clock) -> Self {
        Self {
            clock,
            limit,
            spent: Duration::ZERO,
            completed: 0,
        }
    }

    pub(crate) fn run<T>(&mut self, work: impl FnOnce() -> Option<T>) -> Option<T> {
        if self.completed != 0 && self.spent >= self.limit {
            return None;
        }
        let start = (self.clock)();
        let result = work()?;
        self.spent += (self.clock)().saturating_duration_since(start);
        self.completed += 1;
        Some(result)
    }
}
