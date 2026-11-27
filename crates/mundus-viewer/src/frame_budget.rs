use std::time::{Duration, Instant};

/// Measures resumable work charged to one frame. An indivisible first
/// operation may overrun so a positive allowance always permits progress.
pub(crate) struct FrameBudget<Clock> {
    clock: Clock,
    attempted: bool,
    pub(crate) limit: Duration,
    pub(crate) spent: Duration,
    pub(crate) completed: usize,
}

impl<Clock: FnMut() -> Instant> FrameBudget<Clock> {
    pub(crate) fn new(limit: Duration, clock: Clock) -> Self {
        Self {
            clock,
            attempted: false,
            limit,
            spent: Duration::ZERO,
            completed: 0,
        }
    }

    pub(crate) fn has_time(&self) -> bool {
        !self.attempted || self.spent < self.limit
    }

    pub(crate) fn run<T>(&mut self, work: impl FnOnce() -> Option<T>) -> Option<T> {
        if !self.has_time() {
            return None;
        }
        self.attempted = true;
        let start = (self.clock)();
        let result = work();
        self.spent += (self.clock)().saturating_duration_since(start);
        self.completed += usize::from(result.is_some());
        result
    }
}

pub(crate) fn repay_frame_debt(debt: &mut Duration, allowance: Duration) -> Option<Duration> {
    let remaining = allowance.saturating_sub(*debt);
    *debt = debt.saturating_sub(allowance);
    (!remaining.is_zero()).then_some(remaining)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, collections::VecDeque};

    #[test]
    fn an_unsuccessful_attempt_spends_the_publication_allowance() {
        let start = Instant::now();
        let now = Cell::new(start);
        let limit = Duration::from_micros(10);
        let mut budget = FrameBudget::new(limit, || now.get());
        assert_eq!(
            budget.run(|| {
                now.set(start + Duration::from_micros(12));
                None::<()>
            }),
            None
        );
        assert_eq!(budget.completed, 0);
        assert_eq!(budget.spent, Duration::from_micros(12));
        assert!(!budget.has_time());
        assert_eq!(
            budget.run::<()>(|| panic!("exhausted budget admitted more work")),
            None
        );
    }

    #[test]
    fn publication_uses_the_remaining_allowance_after_partial_repayment() {
        let start = Instant::now();
        let now = Cell::new(start);
        let mut debt = Duration::from_micros(41);
        let allowance = repay_frame_debt(&mut debt, Duration::from_micros(500));
        assert_eq!(allowance, Some(Duration::from_micros(459)));
        assert_eq!(debt, Duration::ZERO);

        let mut queued_pages = VecDeque::from([(1, 400), (2, 80), (3, 1)]);
        let mut budget = FrameBudget::new(allowance.unwrap(), || now.get());
        let mut apply = || {
            let (id, elapsed_us) = queued_pages.pop_front()?;
            now.set(now.get() + Duration::from_micros(elapsed_us));
            Some(id)
        };
        assert_eq!(budget.run(&mut apply), Some(1));
        assert_eq!(budget.run(&mut apply), Some(2));
        assert_eq!(budget.run(&mut apply), None);
        assert_eq!(queued_pages.front(), Some(&(3, 1)));
        assert_eq!(
            budget.spent.saturating_sub(budget.limit),
            Duration::from_micros(21)
        );
    }

    #[test]
    fn publication_defers_when_repayment_consumes_the_allowance() {
        let allowance = Duration::from_micros(500);
        let mut debt = Duration::from_micros(1000);
        assert_eq!(repay_frame_debt(&mut debt, allowance), None);
        assert_eq!(debt, allowance);
        assert_eq!(repay_frame_debt(&mut debt, allowance), None);
        assert_eq!(debt, Duration::ZERO);
        assert_eq!(repay_frame_debt(&mut debt, allowance), Some(allowance));
    }
}
