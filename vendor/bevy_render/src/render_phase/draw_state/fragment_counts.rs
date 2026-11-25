use crate::render_resource::RenderPipelineId;
use std::collections::HashMap;
use wgpu::{QuerySet, RenderPass};

/// Only sampled physical pipelines with verified shader and source membership.
#[derive(Default, Debug)]
pub struct FragmentClasses(HashMap<RenderPipelineId, Option<bool>>);
impl FragmentClasses {
    pub fn certify(&mut self, pipeline: RenderPipelineId, mask: bool) {
        self.0
            .entry(pipeline)
            .and_modify(|old| {
                if *old != Some(mask) {
                    *old = None;
                }
            })
            .or_insert(Some(mask));
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct FragmentCounts {
    pub mask_draws: u64,
    pub other_draws: u64,
    pub unknown_draws: u64,
    pub intervals: u32,
    /// First query slot and masked draw count at the stock-to-proxy boundary.
    pub proxy_start: Option<(u32, u64)>,
    pub raw: bool,
    pub saturated: bool,
}

#[derive(Debug, Default)]
struct Runs {
    counts: FragmentCounts,
    active: bool,
}

impl Runs {
    fn next(&mut self, class: Option<bool>, capacity: u32) -> (bool, Option<u32>) {
        match class {
            Some(true) => self.counts.mask_draws += 1,
            Some(false) => self.counts.other_draws += 1,
            None => self.counts.unknown_draws += 1,
        }
        let end = self.active && class != Some(true);
        if end {
            self.active = false;
        }
        if class == Some(true) && !self.active {
            let index = self.counts.intervals;
            if index == capacity {
                self.counts.saturated = true;
            } else {
                self.counts.intervals += 1;
                self.active = true;
                return (end, Some(index));
            }
        }
        (end, None)
    }
}

/// Vulkan fragment statistics for runs of certified draws in original order.
#[derive(Debug)]
pub struct FragmentSegments {
    classes: FragmentClasses,
    queries: QuerySet,
    runs: Runs,
}
impl FragmentSegments {
    pub fn new(queries: QuerySet, classes: FragmentClasses) -> Self {
        Self {
            classes,
            queries,
            runs: Runs::default(),
        }
    }
    pub(super) fn draw(
        &mut self,
        pass: &mut RenderPass,
        pipeline: Option<RenderPipelineId>,
        direct: bool,
    ) {
        let class = direct
            .then(|| pipeline.and_then(|p| self.classes.0.get(&p).copied().flatten()))
            .flatten();
        let (end, begin) = self.runs.next(class, self.queries.count());
        if end {
            pass.end_pipeline_statistics_query();
        }
        if let Some(index) = begin {
            pass.begin_pipeline_statistics_query(&self.queries, index);
        }
    }
    pub(super) fn proxy_suffix(&mut self, pass: &mut RenderPass) {
        if self.runs.active {
            pass.end_pipeline_statistics_query();
            self.runs.active = false;
        }
        self.runs.counts.proxy_start =
            Some((self.runs.counts.intervals, self.runs.counts.mask_draws));
    }

    pub(super) fn unknown_raw(&mut self, pass: &mut RenderPass) {
        if self.runs.active {
            pass.end_pipeline_statistics_query();
            self.runs.active = false;
        }
        self.runs.counts.raw = true;
    }
    pub(super) fn finish(self, pass: &mut RenderPass) -> FragmentCounts {
        if self.runs.active {
            pass.end_pipeline_statistics_query();
        }
        self.runs.counts
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn physical_order_coalesces_masks_and_refuses_truncated_totals() {
        let mut runs = Runs::default();
        assert_eq!(runs.next(Some(true), 2), (false, Some(0)));
        assert_eq!(runs.next(Some(true), 2), (false, None));
        assert_eq!(runs.next(Some(false), 2), (true, None));
        assert_eq!(runs.next(Some(true), 2), (false, Some(1)));
        assert_eq!(runs.next(None, 2), (true, None));
        assert_eq!(runs.next(Some(true), 2), (false, None));
        assert!(runs.counts.saturated);
        assert_eq!(
            (
                runs.counts.intervals,
                runs.counts.mask_draws,
                runs.counts.other_draws,
                runs.counts.unknown_draws
            ),
            (2, 4, 1, 1)
        );
    }
}
