use std::time::{Duration, Instant};

/// One ledger spans main-world extraction, preparation and both render passes.
/// Stopwatches run only around optional work, never around the stock command.
#[derive(Default)]
pub(super) struct Budget {
    pub limit: Duration,
    pub spent: Duration,
}

impl Budget {
    pub fn remaining(&self, ceiling: Duration) -> Duration {
        ceiling.min(self.limit).saturating_sub(self.spent)
    }

    pub fn deadline(&self, start: Instant, ceiling: Duration) -> Option<Instant> {
        let left = self.remaining(ceiling);
        (!left.is_zero()).then(|| start.checked_add(left)).flatten()
    }

    /// Early opaque and mask precede main opaque and mask. Reserving time
    /// for later phases prevents a turn's first opaque bin claiming the frame.
    pub fn draw_ceiling(&self, phase: usize) -> Duration {
        let reserve = match phase {
            2 => 3,
            3 => 2,
            0 => 1,
            1 => 0,
            _ => unreachable!(),
        };
        self.limit - self.limit / 8 * reserve
    }

    pub fn charge(&mut self, start: Instant, end: Instant) -> Duration {
        let cost = end.saturating_duration_since(start);
        self.spent = self.spent.saturating_add(cost);
        cost
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn later_passes_share_one_elapsed_ledger_and_do_not_charge_stock_draws() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        let mut b = Budget {
            limit: ms(8),
            spent: Duration::ZERO,
        };
        b.charge(t, t + ms(1));
        assert_eq!(
            b.deadline(t + ms(100), b.draw_ceiling(2)),
            Some(t + ms(104))
        );
        b.charge(t + ms(100), t + ms(104));
        assert_eq!(b.deadline(t, b.draw_ceiling(2)), None);
        for (phase, elapsed) in [(3, 1), (0, 1), (1, 1)] {
            assert_eq!(b.deadline(t, b.draw_ceiling(phase)), Some(t + ms(elapsed)));
            b.charge(t, t + ms(elapsed));
        }
        for p in 0..4 {
            assert_eq!(b.deadline(t, b.draw_ceiling(p)), None);
        }
        assert_eq!(b.spent, b.limit);
    }
}
