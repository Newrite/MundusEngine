//! Retain the result of a complete ordinary directional selection.

use std::{collections::BTreeSet, sync::Arc};

use bevy::{camera::primitives::Frustum, prelude::Entity};

use crate::forest_tier_startup::{ForestTierPublication, ForestTierWindow};

use super::{
    Demand, Directional, DirectionalForestHlod, DirectionalForestView, ForestFrontierFootprints,
    ForestFrontierScope, Group, HlodDistanceBands, HlodNode, Inputs, RegionalCanopies, Windows,
};

pub(super) struct Selection {
    // The two immutable publications fence the available plans and slab receipts.
    admitted: Option<ForestTierPublication>,
    early: Option<ForestTierPublication>,
    roots: Box<[ForestFrontierScope]>,
    views: Box<[View]>,
    bands: HlodDistanceBands,
    max_source_draws: u32,
    visibility_replay: bool,
    availability: Availability,
    active_groups: Box<[Arc<Group>]>,
    evaluated_groups: Box<[Arc<Group>]>,
    pub(super) demand: Demand,
}

#[derive(PartialEq, Eq)]
pub(super) struct Availability {
    stock: StockInputs,
    model: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct StockInputs {
    placement: u64,
    source: u64,
    mesh: (u64, u64),
    detail: u64,
}

impl Availability {
    pub(super) fn current(input: &Inputs<'_>) -> Self {
        Self {
            stock: StockInputs::current(input),
            model: input.models.selection_revision(),
        }
    }
}

impl StockInputs {
    pub(super) fn current(input: &Inputs<'_>) -> Self {
        Self {
            placement: input.stream.texture_binding_revision(),
            source: input.source.revision(),
            mesh: input.geometry.forest_model_backing_revision(),
            detail: input.geometry.full_detail_revision(),
        }
    }
}

struct View {
    receiver: DirectionalForestView,
    regional: bool,
    covered: Box<[HlodNode]>,
}

impl Selection {
    pub(super) fn capture<'a>(
        selection: &Directional,
        demand: &Demand,
        roots: impl Iterator<Item = &'a ForestFrontierFootprints>,
        views: &[DirectionalForestView],
        bands: HlodDistanceBands,
        policy: DirectionalForestHlod,
        input: &Inputs<'_>,
        availability: Availability,
    ) -> Option<Self> {
        let Windows { admitted, early } = input.windows;
        if (admitted.is_none() && early.is_none()) || availability != Availability::current(input) {
            return None;
        }
        let roots: Box<_> = roots.map(root_scope).collect();
        let mut seen = BTreeSet::new();
        let active_groups = selection
            .cuts
            .values()
            .flat_map(|cut| cut.groups.iter())
            .filter(|group| seen.insert(Arc::as_ptr(group).addr()))
            .cloned()
            .collect();
        let evaluated_groups = selection
            .groups
            .values()
            .filter(|group| seen.insert(Arc::as_ptr(group).addr()))
            .cloned()
            .collect();
        let views = views
            .iter()
            .map(|&receiver| {
                let regional = active_region(input.regional, receiver);
                View {
                    receiver,
                    regional: regional.is_some(),
                    covered: applied_regions(regional, receiver).collect(),
                }
            })
            .collect();
        Some(Self {
            admitted: admitted.map(ForestTierWindow::publication),
            early: early.map(ForestTierWindow::publication),
            roots,
            views,
            bands,
            max_source_draws: policy.max_source_draws.get(),
            visibility_replay: policy.visibility_replay,
            availability,
            active_groups,
            evaluated_groups,
            demand: demand.clone(),
        })
    }

    pub(super) fn same_coverage(
        &self,
        views: &[DirectionalForestView],
        regional: Option<&RegionalCanopies>,
    ) -> bool {
        self.views.len() == views.len()
            && self.views.iter().zip(views).all(|(cached, &live)| {
                let regional = active_region(regional, live);
                cached.receiver.pass == live.pass
                    && cached.regional == regional.is_some()
                    && applied_regions(regional, live).eq(cached.covered.iter().copied())
            })
    }

    pub(super) fn current<'a>(
        &self,
        selection: &Directional,
        roots: impl Iterator<Item = &'a ForestFrontierFootprints>,
        views: &[DirectionalForestView],
        bands: HlodDistanceBands,
        policy: DirectionalForestHlod,
        input: &Inputs<'_>,
    ) -> bool {
        self.bands == bands
            && self.availability == Availability::current(input)
            && self.max_source_draws == policy.max_source_draws.get()
            && self.visibility_replay == policy.visibility_replay
            && same_publication(input.windows.admitted, self.admitted.as_ref())
            && same_publication(input.windows.early, self.early.as_ref())
            && self.roots.iter().copied().eq(roots.map(root_scope))
            && self
                .views
                .iter()
                .zip(views)
                .all(|(cached, &live)| same_receiver(cached.receiver, live))
            && selection.cuts.iter().all(|(&(pass, root), cut)| {
                // Applied cuts can remain outside the current rolling window.
                cut.receipt.frame().is_some()
                    && !input
                        .regional
                        .is_some_and(|regional| regional.covers(pass, root))
            })
            && self.active_groups.iter().all(|group| group.current(input))
            && self
                .evaluated_groups
                .iter()
                .all(|group| group.selection_current(input))
    }
}

pub(super) fn same_receiver(left: DirectionalForestView, right: DirectionalForestView) -> bool {
    left.pass == right.pass
        && left.position == right.position
        && left.clip_from_world == right.clip_from_world
        && same_frustum(&left.frustum, &right.frustum)
}

fn root_scope(footprint: &ForestFrontierFootprints) -> ForestFrontierScope {
    footprint.scope_for(Entity::PLACEHOLDER)
}

fn same_publication(
    window: Option<&ForestTierWindow>,
    publication: Option<&ForestTierPublication>,
) -> bool {
    match (window, publication) {
        (Some(window), Some(publication)) => window.matches_publication(publication),
        (None, None) => true,
        _ => false,
    }
}

fn active_region(
    regional: Option<&RegionalCanopies>,
    view: DirectionalForestView,
) -> Option<&RegionalCanopies> {
    regional.filter(|regions| regions.has_cut(view.pass))
}

fn applied_regions(
    regional: Option<&RegionalCanopies>,
    view: DirectionalForestView,
) -> impl Iterator<Item = HlodNode> + '_ {
    regional
        .into_iter()
        .flat_map(move |regional| regional.applied_nodes(view.pass))
}

fn same_frustum(left: &Frustum, right: &Frustum) -> bool {
    left.half_spaces
        .iter()
        .zip(&right.half_spaces)
        .all(|(left, right)| left.normal_d() == right.normal_d())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::{
        prelude::{Mat4, Vec3},
        shape::ViewFrustum,
    };

    #[test]
    fn moving_caster_prism_invalidates_a_settled_view() {
        let first = Frustum(ViewFrustum::from_clip_from_world(&Mat4::IDENTITY));
        let changed = Frustum(ViewFrustum::from_clip_from_world(&Mat4::from_translation(
            Vec3::X,
        )));
        assert!(same_frustum(&first, &first));
        assert!(!same_frustum(&first, &changed));
    }
}
