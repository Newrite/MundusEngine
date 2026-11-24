//! One consumer's complete coverage choice for an authenticated forest tier.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::sync::Arc;

use bevy::prelude::Entity;
use mundus_vfs::{ResourceFingerprint, Vfs};
use mundus_world::hlod::node_packet::NodeChildMembership;
use mundus_world::hlod::node_packet::tier::{
    NodeTierBinding, NodeTierPlan, NodeTierRun, NodeTierSlab,
};
use mundus_world::hlod::selection::{
    HlodCoverage, HlodCoverageCheck, HlodCoverageReadiness, HlodCoverageReceipt, HlodDistance,
    HlodDistanceBands, HlodFrontier,
};
use mundus_world::hlod::{HlodLevel, HlodNode, HlodRequest};
use mundus_world::{Bounds, WorldError};

const BANDS_KEY: &str = "settings/forest-spatial-bands.json";
const BANDS_BYTES: u64 = 64 << 10;
const MAX_SLABS: usize = 16;

pub(crate) struct ForestSpatialIndex {
    bands: HlodDistanceBands,
    footprints: BTreeMap<HlodNode, TierFootprint>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ForestTierScope {
    pub(crate) room: Entity,
    pub(crate) authority: [u8; 32],
    pub(crate) request: HlodRequest,
    pub(crate) geometry_manifest: ResourceFingerprint,
}

/// Borrowed against the currently mounted room. Reacquire after deferring any
/// decision or compare its scope at the eventual whole-cut swap.
#[derive(Clone, Copy)]
pub(crate) struct ForestSpatialTiers<'a> {
    scope: ForestTierScope,
    index: &'a ForestSpatialIndex,
    plans: &'a BTreeMap<HlodNode, NodeTierPlan>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ForestBoundsVisibility {
    Outside,
    Intersecting,
    Inside,
}

pub(crate) struct ForestTierCandidate<'a> {
    pub(crate) scope: ForestTierScope,
    pub(crate) check: HlodCoverageCheck,
    /// For a child request this proves the required footprint. The consumer's
    /// token may describe the child's proxy or an already complete finer cut.
    pub(crate) plan: &'a NodeTierPlan,
}

pub(crate) struct ForestTierReady<T> {
    pub(crate) scope: ForestTierScope,
    pub(crate) check: HlodCoverageCheck,
    /// The consumer's exact prepared draw/frontier identity.
    pub(crate) token: T,
}

impl<T> ForestTierReady<T> {
    fn for_candidate(self, scope: ForestTierScope, check: HlodCoverageCheck) -> Option<T> {
        (self.scope == scope && self.check == check).then_some(self.token)
    }
}

pub(crate) struct ForestSpatialSelection<'a, T> {
    pub(crate) cut: ForestSpatialCut<'a, T>,
    pub(crate) prefetch: Option<ForestSpatialPrefetch>,
}

pub(crate) enum ForestSpatialCut<'a, T> {
    /// No occupied slab can contribute to this consumer's view. Keep any retained
    /// selection history for subsequent checks.
    Outside,
    /// The current authenticated recipe proves the entire node empty.
    Empty,
    /// Restore the current ordinary source as one complete cut. The caller
    /// keeps any drawable prior cut until that restoration can swap atomically.
    Source,
    Proxy {
        proxy: ForestTierProxy<'a>,
        ready: T,
    },
    Children([ForestTierChild<T>; 4]),
}

pub(crate) struct ForestTierChild<T> {
    pub(crate) node: HlodNode,
    pub(crate) coverage: ForestChildCoverage<T>,
}

pub(crate) enum ForestChildCoverage<T> {
    Empty,
    Complete(T),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ForestSpatialPrefetch {
    Proxy(HlodNode),
    Children([HlodNode; 4]),
}

impl ForestSpatialIndex {
    pub(crate) fn read_bands(vfs: &Vfs) -> Result<Option<HlodDistanceBands>, WorldError> {
        let len = match vfs.resource_len(BANDS_KEY) {
            Ok(len) => len,
            Err(source) if source.kind() == ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(band_io(source)),
        };
        if len > BANDS_BYTES {
            return Err(WorldError::ReadGrant {
                key: BANDS_KEY.into(),
                required_bytes: len,
                available_bytes: BANDS_BYTES,
            });
        }
        let read = vfs
            .read_range_exact_measured(BANDS_KEY, 0..len, len)
            .map_err(band_io)?;
        HlodDistanceBands::from_bytes(&read.bytes).map(Some)
    }

    pub(crate) fn new(
        bands: HlodDistanceBands,
        request: HlodRequest,
        plans: &BTreeMap<HlodNode, NodeTierPlan>,
        slabs: &BTreeMap<HlodNode, Arc<NodeTierSlab>>,
    ) -> Result<Self, WorldError> {
        let mut footprints = BTreeMap::new();
        for (&node, plan) in plans {
            if plan.node() != node || plan.request() != request {
                return Err(invalid(
                    "forest spatial index received a foreign or stale plan",
                ));
            }
            if matches!(node.level(), HlodLevel::Cell512 | HlodLevel::Cell1024) {
                let children = node
                    .children()
                    .ok_or_else(|| invalid("coarse forest tier lacks its aligned children"))?;
                if children
                    .into_iter()
                    .zip(plan.children())
                    .any(|(child, membership)| {
                        plans
                            .get(&child)
                            .is_none_or(|child_plan| child_plan.membership() != *membership)
                    })
                {
                    return Err(invalid(
                        "forest spatial plan lacks its exact current children",
                    ));
                }
            }
            let expected_slabs = match node.level() {
                HlodLevel::Cell256 => 1,
                HlodLevel::Cell512 => 4,
                HlodLevel::Cell1024 => MAX_SLABS,
                HlodLevel::Cell128 => return Err(invalid("forest tier has no canonical slab")),
            };
            if plan.slabs().len() != expected_slabs {
                return Err(invalid("forest spatial plan has an incomplete slab roster"));
            }
            let mut canonical = Vec::with_capacity(expected_slabs);
            for receipt in plan.slabs() {
                let slab_node = HlodNode::new(HlodLevel::Cell256, receipt.cell)?;
                let slab = slabs.get(&slab_node).ok_or_else(|| {
                    invalid("forest spatial plan is missing a canonical pose slab")
                })?;
                if slab.receipt() != receipt || !slab.packet().matches_request(request) {
                    return Err(invalid(
                        "forest spatial plan and canonical pose slab disagree",
                    ));
                }
                canonical.push(slab.clone());
            }
            let footprint = TierFootprint::build(plan, canonical)?;
            footprints.insert(node, footprint);
        }
        Ok(Self { bands, footprints })
    }

    pub(crate) fn current<'a>(
        &'a self,
        scope: ForestTierScope,
        plans: &'a BTreeMap<HlodNode, NodeTierPlan>,
    ) -> ForestSpatialTiers<'a> {
        ForestSpatialTiers {
            scope,
            index: self,
            plans,
        }
    }
}

impl<'a> ForestSpatialTiers<'a> {
    pub(crate) fn scope(self) -> ForestTierScope {
        self.scope
    }

    pub(crate) fn proxy_admission(self, node: HlodNode, eye: [f32; 3]) -> Option<(bool, bool)> {
        let bounds = self.plans.get(&node)?.bounds()?;
        let distance = HlodDistance::to_bounds(eye, bounds).ok()?;
        let band = self.index.bands.band(node.level());
        Some((
            band.wants_proxy(distance, false),
            band.wants_proxy(distance, true),
        ))
    }

    /// The full authored plan cost over this node's complete footprint.
    pub(crate) fn authored_cost(self, node: HlodNode) -> Option<ForestTierDrawCost> {
        Some(self.index.footprints.get(&node)?.cost)
    }

    /// Bounded preparation lookup for this node's authored proxy, including a
    /// 256 m child requested by a coarser neighbor. This visit does no readiness
    /// checks and leaves the current applied coverage untouched. Use
    /// `Inside` for every box when preparing a complete resident proxy.
    pub(crate) fn proxy(
        self,
        node: HlodNode,
        classify: impl FnMut(Bounds) -> ForestBoundsVisibility,
    ) -> Option<ForestTierProxy<'a>> {
        let plan = self.plans.get(&node)?;
        let footprint = self.index.footprints.get(&node)?;
        let visible = footprint.classify(plan.bounds()?, classify);
        (visible.slab_mask != 0).then_some(ForestTierProxy {
            plan,
            footprint,
            visible,
        })
    }

    /// Select a single complete cut of an authenticated 512 or 1024 m node.
    /// Keep the current drawable cut until the returned cut can be applied
    /// atomically. Each consumer supplies its own last applied coverage and
    /// readiness tokens for the same view and placement generation. A ready
    /// token covers all rows, even when this view culls some. Supply the eye and
    /// classifier in the same world coordinates as the packet bounds.
    pub(crate) fn select<T>(
        self,
        node: HlodNode,
        eye: [f32; 3],
        previous: HlodCoverage,
        classify: impl FnMut(Bounds) -> ForestBoundsVisibility,
        mut ready: impl FnMut(ForestTierCandidate<'a>) -> Option<ForestTierReady<T>>,
    ) -> Result<Option<ForestSpatialSelection<'a, T>>, WorldError> {
        if !matches!(node.level(), HlodLevel::Cell512 | HlodLevel::Cell1024) {
            return Ok(None);
        }
        let Some(plan) = self.plans.get(&node) else {
            return Ok(None);
        };
        let Some(bounds) = plan.bounds() else {
            return Ok(Some(ForestSpatialSelection {
                cut: ForestSpatialCut::Empty,
                prefetch: None,
            }));
        };
        let Some(proxy) = self.proxy(node, classify) else {
            return Ok(Some(ForestSpatialSelection {
                cut: ForestSpatialCut::Outside,
                prefetch: None,
            }));
        };
        let children = node
            .children()
            .ok_or_else(|| invalid("coarse forest tier lacks its aligned children"))?;
        let distance = HlodDistance::to_bounds(eye, bounds)?;
        let request = self.scope.request;
        let mut proxy_ready = None;
        let mut child_ready = children.map(|_| None);
        let selection = self.index.bands.select(node, distance, previous, |check| {
            let receipt = match check {
                HlodCoverageCheck::Proxy(_) => {
                    proxy_ready = ready(ForestTierCandidate {
                        scope: self.scope,
                        check,
                        plan,
                    })
                    .and_then(|receipt| receipt.for_candidate(self.scope, check));
                    proxy_ready
                        .as_ref()
                        .map(|_| HlodCoverageReceipt::Complete(request))
                }
                HlodCoverageCheck::Child(child) => children
                    .iter()
                    .position(|&node| node == child)
                    .and_then(|index| {
                        let plan = self.plans.get(&child)?;
                        let (cover, receipt) = if plan.membership() == NodeChildMembership::Empty {
                            (
                                ForestChildCoverage::Empty,
                                HlodCoverageReceipt::Empty(request),
                            )
                        } else {
                            let token = ready(ForestTierCandidate {
                                scope: self.scope,
                                check,
                                plan,
                            })?
                            .for_candidate(self.scope, check)?;
                            (
                                ForestChildCoverage::Complete(token),
                                HlodCoverageReceipt::Complete(request),
                            )
                        };
                        child_ready[index] = Some(ForestTierChild {
                            node: child,
                            coverage: cover,
                        });
                        Some(receipt)
                    }),
                HlodCoverageCheck::Source(_) => None,
            };
            HlodCoverageReadiness {
                current: request,
                receipt,
            }
        });
        let cut = match selection.frontier {
            HlodFrontier::Source => ForestSpatialCut::Source,
            HlodFrontier::Proxy(_) => ForestSpatialCut::Proxy {
                proxy,
                ready: proxy_ready.ok_or_else(|| invalid("forest proxy receipt was lost"))?,
            },
            HlodFrontier::Children(_) => {
                let [Some(a), Some(b), Some(c), Some(d)] = child_ready else {
                    return Err(invalid("forest child receipts were incomplete"));
                };
                ForestSpatialCut::Children([a, b, c, d])
            }
        };
        let prefetch = match selection.prefetch {
            Some(HlodCoverage::Proxy) => Some(ForestSpatialPrefetch::Proxy(node)),
            Some(HlodCoverage::Children) => Some(ForestSpatialPrefetch::Children(children)),
            _ => None,
        };
        Ok(Some(ForestSpatialSelection { cut, prefetch }))
    }
}

pub(crate) struct ForestTierProxy<'a> {
    pub(crate) plan: &'a NodeTierPlan,
    footprint: &'a TierFootprint,
    visible: VisibleSlabs,
}

impl<'a> ForestTierProxy<'a> {
    /// Enumerate visible canonical ranges in binding order. The consumer can
    /// reuse existing range/pose storage; no per-member check occurs here.
    /// Use the same conservative visibility test used for the initial selection.
    /// The returned cost describes the admitted range candidates before GPU work.
    pub(crate) fn visit_visible_runs(
        &self,
        mut classify: impl FnMut(Bounds) -> ForestBoundsVisibility,
        mut visit: impl FnMut(&'a NodeTierBinding, &'a NodeTierRun, &'a Arc<NodeTierSlab>),
    ) -> ForestTierDrawCost {
        let mut admitted = ForestTierDrawCost::default();
        for draw in self.plan.draws() {
            let initial_runs = admitted.runs;
            for run in &draw.runs {
                let bit = 1 << run.slab;
                if self.visible.slab_mask & bit == 0
                    || self.visible.partial_mask & bit != 0
                        && classify(run.bounds) == ForestBoundsVisibility::Outside
                {
                    continue;
                }
                admitted.add_run(&draw.binding, run);
                visit(
                    &draw.binding,
                    run,
                    &self.footprint.canonical[run.slab as usize],
                );
            }
            admitted.bindings += usize::from(admitted.runs != initial_runs);
        }
        admitted
    }
}

/// Logical binding and run costs. The renderer reports physical commands after
/// any allocator splits and its own final visibility work.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ForestTierDrawCost {
    pub(crate) bindings: usize,
    pub(crate) runs: usize,
    pub(crate) rows: u64,
    pub(crate) indices: u64,
}

impl ForestTierDrawCost {
    pub(crate) fn triangles(self) -> u64 {
        self.indices / 3
    }

    fn add_run(&mut self, binding: &NodeTierBinding, run: &NodeTierRun) {
        let rows = u64::from(run.rows.end - run.rows.start);
        self.runs += 1;
        self.rows += rows;
        self.indices += rows * u64::from(binding.indices.get());
    }
}

struct TierFootprint {
    slabs: [Option<Bounds>; MAX_SLABS],
    occupied: u16,
    canonical: Vec<Arc<NodeTierSlab>>,
    cost: ForestTierDrawCost,
}

#[derive(Default, Debug, Eq, PartialEq)]
struct VisibleSlabs {
    slab_mask: u16,
    partial_mask: u16,
}

impl TierFootprint {
    fn build(plan: &NodeTierPlan, canonical: Vec<Arc<NodeTierSlab>>) -> Result<Self, WorldError> {
        let mut slabs = [None; MAX_SLABS];
        let mut occupied = 0;
        let mut cost = ForestTierDrawCost {
            bindings: plan.draws().len(),
            ..ForestTierDrawCost::default()
        };
        for draw in plan.draws() {
            for run in &draw.runs {
                let index = run.slab as usize;
                if index >= plan.slabs().len() {
                    return Err(invalid("forest tier run addresses a missing slab"));
                }
                let required = plan
                    .bounds()
                    .ok_or_else(|| invalid("empty forest tier has a draw run"))?;
                if !required.contains(run.bounds.min) || !required.contains(run.bounds.max) {
                    return Err(invalid("forest tier run falls outside its declared bounds"));
                }
                slabs[index] =
                    Some(slabs[index].map_or(run.bounds, |prior| union(prior, run.bounds)));
                occupied |= 1 << index;
                cost.add_run(&draw.binding, run);
            }
        }
        for (index, receipt) in plan.slabs().iter().enumerate() {
            if (occupied & (1 << index) == 0) != (receipt.rows == 0) {
                return Err(invalid(
                    "forest tier occupied slabs disagree with its draw ranges",
                ));
            }
        }
        if (occupied == 0) != (plan.membership() == NodeChildMembership::Empty) {
            return Err(invalid(
                "forest tier footprint disagrees with its membership",
            ));
        }
        Ok(Self {
            slabs,
            occupied,
            canonical,
            cost,
        })
    }

    fn classify(
        &self,
        aggregate: Bounds,
        mut classify: impl FnMut(Bounds) -> ForestBoundsVisibility,
    ) -> VisibleSlabs {
        match classify(aggregate) {
            ForestBoundsVisibility::Outside => VisibleSlabs::default(),
            ForestBoundsVisibility::Inside => VisibleSlabs {
                slab_mask: self.occupied,
                partial_mask: 0,
            },
            ForestBoundsVisibility::Intersecting => {
                let mut visible = VisibleSlabs::default();
                for (index, bounds) in self.slabs.iter().enumerate() {
                    let Some(bounds) = bounds else { continue };
                    let bit = 1 << index;
                    match classify(*bounds) {
                        ForestBoundsVisibility::Outside => {}
                        ForestBoundsVisibility::Inside => visible.slab_mask |= bit,
                        ForestBoundsVisibility::Intersecting => {
                            visible.slab_mask |= bit;
                            visible.partial_mask |= bit;
                        }
                    }
                }
                visible
            }
        }
    }
}

fn union(a: Bounds, b: Bounds) -> Bounds {
    Bounds {
        min: std::array::from_fn(|axis| a.min[axis].min(b.min[axis])),
        max: std::array::from_fn(|axis| a.max[axis].max(b.max[axis])),
    }
}

fn invalid(message: &str) -> WorldError {
    WorldError::Invalid(message.into())
}

fn band_io(source: std::io::Error) -> WorldError {
    WorldError::Io {
        key: BANDS_KEY.into(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CURRENT: HlodRequest = HlodRequest {
        source_generation: 3,
        sequence: 2,
    };

    fn bounds(x: [f32; 2], height: f32) -> Bounds {
        Bounds {
            min: [x[0], 0., 0.],
            max: [x[1], height, 1.],
        }
    }

    #[test]
    fn tall_sparse_aggregate_refines_without_treating_empty_gaps_as_visible() {
        use ForestBoundsVisibility::{Inside, Intersecting, Outside};
        let left = bounds([-1000., -980.], 1000.);
        let right = bounds([980., 1000.], 10.);
        let aggregate = union(left, right);
        let mut slabs = [None; MAX_SLABS];
        slabs[0] = Some(left);
        slabs[15] = Some(right);
        let footprint = TierFootprint {
            slabs,
            occupied: 1 | (1 << 15),
            canonical: Vec::new(),
            cost: ForestTierDrawCost::default(),
        };
        let mut visits = 0;
        let outside = footprint.classify(aggregate, |bounds| {
            visits += 1;
            if bounds == aggregate {
                Intersecting
            } else {
                Outside
            }
        });
        assert_eq!(outside, VisibleSlabs::default());
        assert_eq!(visits, 3);

        let grazing = footprint.classify(aggregate, |bounds| {
            if bounds == left {
                Outside
            } else {
                Intersecting
            }
        });
        assert_eq!(grazing.slab_mask, 1 << 15);
        assert_eq!(grazing.partial_mask, 1 << 15);

        let mut visits = 0;
        let whole = footprint.classify(aggregate, |_| {
            visits += 1;
            Inside
        });
        assert_eq!(whole.slab_mask, footprint.occupied);
        assert_eq!(whole.partial_mask, 0);
        assert_eq!(visits, 1);
    }

    #[test]
    fn readiness_tokens_require_the_current_scope_and_exact_frontier() {
        let node = HlodNode::new(HlodLevel::Cell1024, [-2, 3]).unwrap();
        let scope = ForestTierScope {
            room: Entity::PLACEHOLDER,
            authority: [1; 32],
            request: CURRENT,
            geometry_manifest: ResourceFingerprint {
                len: 1,
                digest: [2; 32],
            },
        };
        let check = HlodCoverageCheck::Proxy(node);
        let token = |scope, check| ForestTierReady {
            scope,
            check,
            token: 42,
        };
        assert_eq!(token(scope, check).for_candidate(scope, check), Some(42));
        let stale = ForestTierScope {
            request: HlodRequest {
                source_generation: 2,
                ..CURRENT
            },
            ..scope
        };
        assert_eq!(token(stale, check).for_candidate(scope, check), None);
        let wrong_source = ForestTierScope {
            authority: [3; 32],
            ..scope
        };
        assert_eq!(token(wrong_source, check).for_candidate(scope, check), None);
        let wrong_cut = HlodCoverageCheck::Child(node.children().unwrap()[0]);
        assert_eq!(token(scope, wrong_cut).for_candidate(scope, check), None);
    }

    #[test]
    fn coastal_spatial_bands_are_authored_and_decode_with_the_existing_selector() {
        let bands = HlodDistanceBands::from_bytes(include_bytes!(
            "../../../data/coastal-forest-tiers/settings/forest-spatial-bands.json"
        ))
        .unwrap();
        assert_eq!(bands.band(HlodLevel::Cell512).exit_meters(), 1400.);
        assert_eq!(bands.band(HlodLevel::Cell1024).exit_meters(), 3700.);
    }
}
