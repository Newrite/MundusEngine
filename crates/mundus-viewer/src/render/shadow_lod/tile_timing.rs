//! Inclusive GPU cost for one staged static sun tile chunk.

use std::time::Duration;

#[derive(Clone, Copy)]
pub(super) struct TileTiming {
    pub compute: Duration,
    pub raster: Duration,
    pub gap: Duration,
    pub inclusive: Duration,
}

impl TileTiming {
    pub fn from_ticks(ticks: [u64; 4], tick_ns: f32) -> Option<Self> {
        let [compute, end_compute, raster, end_raster] = ticks;
        if compute == 0
            || end_compute <= compute
            || raster < end_compute
            || end_raster < raster
            || !tick_ns.is_finite()
            || tick_ns <= 0.
        {
            return None;
        }
        let duration = |ticks: u64| {
            let ns = (ticks as f64 * f64::from(tick_ns)).ceil();
            (ns < u64::MAX as f64).then(|| Duration::from_nanos(ns as u64))
        };
        Some(Self {
            compute: duration(end_compute - compute)?,
            raster: duration(end_raster - raster)?,
            gap: duration(raster - end_compute)?,
            inclusive: duration(end_raster - compute)?,
        })
    }
}

pub(super) struct TileCosts {
    fixed_ns: u64,
    ns_per_index: f64,
}

impl TileCosts {
    pub fn new(fixed_ns: u32, ns_per_index: f64) -> Self {
        Self {
            fixed_ns: u64::from(fixed_ns),
            ns_per_index,
        }
    }

    pub fn fixed_ns(&self) -> u64 {
        self.fixed_ns
    }

    pub fn cost(&self, work: u64) -> Option<Duration> {
        let ns = (work as f64 * self.ns_per_index + self.fixed_ns as f64).ceil();
        (ns > 0. && ns < u64::MAX as f64).then(|| Duration::from_nanos(ns as u64))
    }

    pub fn index_capacity(&self, remaining: Duration) -> u64 {
        ((remaining.as_nanos() as f64 - self.fixed_ns as f64) / self.ns_per_index).floor() as u64
    }

    /// Include the actual gap and a 25% margin. Each failed estimate grows at
    /// least one quarter of its own fixed cost. Older observations therefore
    /// cannot compound an already sufficient current margin.
    pub fn recover(
        &mut self,
        timing: TileTiming,
        issued_fixed_ns: u64,
        index_work: u64,
        frame_budget: Duration,
    ) -> Option<u64> {
        let index_ns = (index_work as f64 * self.ns_per_index).ceil() as u64;
        let measured = u64::try_from(timing.inclusive.as_nanos()).ok()?;
        let gap = u64::try_from(timing.gap.as_nanos()).ok()?;
        let fixed_sample = gap.max(measured.saturating_sub(index_ns));
        let margin = |ns: u64| ns.saturating_add(ns.div_ceil(4).max(1));
        let next = self
            .fixed_ns
            .max(margin(issued_fixed_ns))
            .max(margin(fixed_sample));
        if u128::from(next) >= frame_budget.as_nanos() {
            return None;
        }
        self.fixed_ns = next;
        Some(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_gap_retries_with_a_fresh_cost_and_old_observations_do_not_compound() {
        let budget = Duration::from_micros(1600);
        let mut model = TileCosts::new(100_000, 0.12);
        let a = TileTiming::from_ticks([1, 3201, 262273, 268417], 1.).unwrap();
        let b = TileTiming::from_ticks([1, 3361, 263457, 276769], 1.).unwrap();
        assert_eq!(a.gap, Duration::from_nanos(259_072));
        assert!(a.inclusive > model.cost(229_836).unwrap());
        assert_eq!(model.recover(a, 100_000, 229_836, budget), Some(323_840));
        assert_eq!(model.recover(b, 100_000, 1_393_704, budget), Some(325_120));
        assert_eq!(model.recover(a, 100_000, 229_836, budget), Some(325_120));
        let retry = model.cost(229_836).unwrap();
        assert!(a.inclusive < retry && retry < budget);
        assert!(model.index_capacity(Duration::from_micros(325)) == 0);
        // A later miss on the already recalibrated work still increases cost.
        let miss = TileTiming::from_ticks([1, 6001, 400001, 414001], 1.).unwrap();
        assert_eq!(model.recover(miss, 325_120, 229_836, budget), Some(492_500));
    }

    #[test]
    fn unsupported_timing_stays_terminal_and_preserves_the_other_tiles_estimates() {
        let budget = Duration::from_micros(1600);
        let mut model = TileCosts::new(100_000, 0.12);
        assert!(TileTiming::from_ticks([12, 13, 10, 15], 1.).is_none());
        let empty = TileTiming::from_ticks([12, 13, 14, 14], 1.).unwrap();
        assert_eq!(empty.raster, Duration::ZERO);
        let impossible = TileTiming::from_ticks([1, 1001, 1_601_001, 1_602_001], 1.).unwrap();
        assert_eq!(model.recover(impossible, 100_000, 1_000, budget), None);
        assert_eq!(model.fixed_ns(), 100_000);
    }
}
