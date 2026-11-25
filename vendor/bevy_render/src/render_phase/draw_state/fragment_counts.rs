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

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum FragmentDrawRole {
    #[default]
    Stock,
    ForestProxy,
}

#[derive(Debug, Default, Clone)]
pub struct FragmentCounts {
    pub mask_draws: u64,
    pub other_draws: u64,
    pub unknown_draws: u64,
    /// Recording order of the physically opened mask queries.
    pub interval_roles: Vec<FragmentDrawRole>,
    pub proxy_mask_draws: u64,
    pub raw: bool,
    pub saturated: bool,
}

#[derive(Debug, Default)]
struct Runs {
    counts: FragmentCounts,
    active: Option<FragmentDrawRole>,
}

impl Runs {
    fn next(
        &mut self,
        class: Option<bool>,
        role: FragmentDrawRole,
        capacity: u32,
    ) -> (bool, Option<u32>) {
        match class {
            Some(true) => {
                self.counts.mask_draws += 1;
                self.counts.proxy_mask_draws += u64::from(role == FragmentDrawRole::ForestProxy);
            }
            Some(false) => self.counts.other_draws += 1,
            None => self.counts.unknown_draws += 1,
        }
        let end = self.active.is_some() && (class != Some(true) || self.active != Some(role));
        if end {
            self.active = None;
        }
        if class == Some(true) && self.active.is_none() {
            let index = self.counts.interval_roles.len() as u32;
            if index == capacity {
                self.counts.saturated = true;
            } else {
                self.counts.interval_roles.push(role);
                self.active = Some(role);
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
    pub(super) role: FragmentDrawRole,
}
impl FragmentSegments {
    pub fn new(queries: QuerySet, classes: FragmentClasses) -> Self {
        Self {
            classes,
            queries,
            runs: Runs::default(),
            role: FragmentDrawRole::Stock,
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
        let (end, begin) = self.runs.next(class, self.role, self.queries.count());
        if end {
            pass.end_pipeline_statistics_query();
        }
        if let Some(index) = begin {
            pass.begin_pipeline_statistics_query(&self.queries, index);
        }
    }
    pub(super) fn unknown_raw(&mut self, pass: &mut RenderPass) {
        if self.runs.active.is_some() {
            pass.end_pipeline_statistics_query();
            self.runs.active = None;
        }
        self.runs.counts.raw = true;
    }
    pub(super) fn finish(self, pass: &mut RenderPass) -> FragmentCounts {
        if self.runs.active.is_some() {
            pass.end_pipeline_statistics_query();
        }
        self.runs.counts
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn interleaved_roles_split_only_masked_physical_commands() {
        use FragmentDrawRole::{ForestProxy, Stock};
        let mut runs = Runs::default();
        for (role, transition) in [
            (Stock, (false, Some(0))),
            (ForestProxy, (true, Some(1))),
            (ForestProxy, (false, None)),
            (Stock, (true, Some(2))),
            (ForestProxy, (true, Some(3))),
        ] {
            assert_eq!(runs.next(Some(true), role, 4), transition);
        }
        assert_eq!(
            runs.counts.interval_roles,
            [Stock, ForestProxy, Stock, ForestProxy]
        );
        assert_eq!(
            (runs.counts.mask_draws, runs.counts.proxy_mask_draws),
            (5, 3)
        );
        assert_eq!(runs.next(Some(true), Stock, 4), (true, None));
        assert!(runs.counts.saturated);
    }

    #[test]
    fn physical_order_coalesces_masks_and_refuses_truncated_totals() {
        let mut runs = Runs::default();
        assert_eq!(
            runs.next(Some(true), FragmentDrawRole::Stock, 2),
            (false, Some(0))
        );
        assert_eq!(
            runs.next(Some(true), FragmentDrawRole::Stock, 2),
            (false, None)
        );
        assert_eq!(
            runs.next(Some(false), FragmentDrawRole::Stock, 2),
            (true, None)
        );
        assert_eq!(
            runs.next(Some(true), FragmentDrawRole::Stock, 2),
            (false, Some(1))
        );
        assert_eq!(runs.next(None, FragmentDrawRole::Stock, 2), (true, None));
        assert_eq!(
            runs.next(Some(true), FragmentDrawRole::Stock, 2),
            (false, None)
        );
        assert!(runs.counts.saturated);
        assert_eq!(
            (
                runs.counts.interval_roles.len(),
                runs.counts.mask_draws,
                runs.counts.other_draws,
                runs.counts.unknown_draws
            ),
            (2, 4, 1, 1)
        );
    }
}
