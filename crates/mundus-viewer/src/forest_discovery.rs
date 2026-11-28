//! Budgeted forest preparation candidates from one current placement index.

use std::{collections::BTreeMap, ops::Range, sync::Arc};

use mundus_vfs::ResourceFingerprint;
use mundus_world::hlod::donors::geometry::GroupPlacementBases;
use mundus_world::hlod::selection::{
    HlodCoverage, HlodCoverageReadiness, HlodCoverageReceipt, HlodDistance, HlodDistanceBands,
};
use mundus_world::hlod::{HlodLevel, HlodNode, HlodRequest};
use mundus_world::{Bounds, PlacementPageId, PlacementPages, WorldError};

use crate::config::forest_lod::RegionalLodBands;

pub(crate) mod dispatch;

pub(crate) struct ForestDiscovery {
    fingerprint: ResourceFingerprint,
    authority: [u8; 32],
    request: HlodRequest,
    bands: HlodDistanceBands,
    regional: Option<RegionalLodBands>,
    nodes: BTreeMap<HlodNode, NodeSource>,
    shards: Vec<PlacementPageId>,
    roots: Vec<RootEntry>,
    cursor_identity: Arc<()>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ForestDiscoveryIntent {
    /// Canonical slab work for the ordinary source and its 128 m leaves.
    Near,
    /// The preferred proxy for current coverage with this view's hysteresis.
    Current,
    /// The alternate frontier close to a band boundary.
    Prefetch,
}

pub(crate) struct ForestDiscoveryCandidate {
    pub(crate) node: HlodNode,
    pub(crate) bounds: Bounds,
    pub(crate) distance: HlodDistance,
    pub(crate) intent: ForestDiscoveryIntent,
}

#[derive(Clone, Copy)]
pub(crate) struct ForestDiscoveryBudget {
    /// Each visit has fixed work, including up to sixteen canonical slab tests.
    pub(crate) max_visits: usize,
    pub(crate) max_candidates: usize,
}

#[derive(Debug, Default)]
pub(crate) struct ForestDiscoveryQuery {
    pub(crate) visited: usize,
    pub(crate) admitted: usize,
    pub(crate) truncated: bool,
}

/// One view's resumable traversal. Reset it when the view's visibility or coverage
/// snapshot changes. A changed eye or index restarts it automatically.
#[derive(Default)]
pub(crate) struct ForestDiscoveryCursor {
    identity: Option<Arc<()>>,
    eye: [f32; 3],
    pending: Vec<Visit>,
}

impl ForestDiscoveryCursor {
    pub(crate) fn reset(&mut self) {
        self.pending.clear();
    }
}

#[derive(Clone, Copy)]
enum Visit {
    Bounds(usize),
    Node { node: HlodNode, prefetch: bool },
    Prefetch(HlodNode),
}

struct NodeSource {
    bounds: Bounds,
    // Populated only for canonical 256 m cells. Coarse nodes reuse these ranges.
    shards: Range<usize>,
    rows_upper_bound: u64,
}

impl NodeSource {
    fn add(&mut self, bounds: Bounds, rows: u64) -> Result<(), WorldError> {
        self.bounds = union(self.bounds, bounds);
        self.rows_upper_bound = self
            .rows_upper_bound
            .checked_add(rows)
            .ok_or_else(overflow)?;
        Ok(())
    }
}

struct RootEntry {
    bounds: Bounds,
    heaviest_rows: u64,
    kind: RootKind,
}

enum RootKind {
    Branch { left: usize, right: usize },
    Root(HlodNode),
}

impl ForestDiscovery {
    pub(crate) fn build(
        pages: &PlacementPages,
        bases: &GroupPlacementBases,
        bands: HlodDistanceBands,
        authority: [u8; 32],
        request: HlodRequest,
    ) -> Result<Self, WorldError> {
        Self::from_shards(
            pages.index_fingerprint(),
            authority,
            request,
            bands,
            pages.pages().iter().filter_map(|page| {
                page.bases
                    .iter()
                    .any(|base| bases.contains(base))
                    .then_some((page.id, page.bounds, page.placement_count as u64))
            }),
        )
    }

    fn from_shards(
        fingerprint: ResourceFingerprint,
        authority: [u8; 32],
        request: HlodRequest,
        bands: HlodDistanceBands,
        shards: impl IntoIterator<Item = (PlacementPageId, Bounds, u64)>,
    ) -> Result<Self, WorldError> {
        let mut index = Self {
            fingerprint,
            authority,
            request,
            bands,
            regional: None,
            nodes: BTreeMap::new(),
            shards: Vec::new(),
            roots: Vec::new(),
            cursor_identity: Arc::new(()),
        };
        for (id, bounds, rows) in shards {
            let cell = HlodNode::new(HlodLevel::Cell256, id.cell)?;
            let ordinal = index.shards.len();
            index.shards.push(id);
            for node in std::iter::successors(Some(cell), |node| node.parent()) {
                let source = index.nodes.entry(node).or_insert(NodeSource {
                    bounds,
                    shards: ordinal..ordinal,
                    rows_upper_bound: 0,
                });
                source.add(bounds, rows)?;
                if node == cell {
                    source.shards.end = index.shards.len();
                }
            }
        }
        let mut roots = index
            .nodes
            .iter()
            .rev()
            .take_while(|(node, _)| node.level() == HlodLevel::Cell1024)
            .map(|(&node, source)| (node, source.bounds, source.rows_upper_bound))
            .collect::<Vec<_>>();
        if !roots.is_empty() {
            let entries = roots.len().checked_mul(2).and_then(|n| n.checked_sub(1));
            index
                .roots
                .try_reserve_exact(entries.ok_or_else(overflow)?)
                .map_err(|_| overflow())?;
            build_roots(&mut roots, &mut index.roots);
        }
        Ok(index)
    }

    /// The owner must also hold the currently mounted room and its selected
    /// placement source. Equal content can appear in several room mounts.
    pub(crate) fn with_regional(mut self, bands: RegionalLodBands) -> Self {
        self.regional = Some(bands);
        self
    }

    pub(crate) fn matches(
        &self,
        pages: &PlacementPages,
        authority: [u8; 32],
        request: HlodRequest,
    ) -> bool {
        self.fingerprint == pages.index_fingerprint()
            && self.authority == authority
            && self.request == request
    }

    /// Visit a disjoint preferred frontier and adjacent prefetch candidates. Return
    /// true from `visit` to charge an admission. Skips still consume the visit budget.
    /// The caller owns visibility, actual plan readiness, and source suppression.
    pub(crate) fn query(
        &self,
        cursor: &mut ForestDiscoveryCursor,
        eye: [f32; 3],
        budget: ForestDiscoveryBudget,
        main_color: bool,
        mut visible: impl FnMut(Bounds) -> bool,
        mut previous: impl FnMut(HlodNode) -> HlodCoverage,
        mut visit: impl FnMut(ForestDiscoveryCandidate) -> bool,
    ) -> Result<ForestDiscoveryQuery, WorldError> {
        if !eye.into_iter().all(f32::is_finite) {
            return Err(WorldError::Invalid(
                "forest discovery eye must be finite".into(),
            ));
        }
        if cursor.eye != eye
            || cursor
                .identity
                .as_ref()
                .is_none_or(|id| !Arc::ptr_eq(id, &self.cursor_identity))
        {
            cursor.pending.clear();
            cursor.identity = Some(self.cursor_identity.clone());
            cursor.eye = eye;
        }
        if cursor.pending.is_empty() && !self.roots.is_empty() {
            cursor.pending.push(Visit::Bounds(0));
        }
        let mut report = ForestDiscoveryQuery::default();
        while report.visited < budget.max_visits && report.admitted < budget.max_candidates {
            let Some(work) = cursor.pending.pop() else {
                break;
            };
            report.visited += 1;
            let admitted = match work {
                Visit::Bounds(root) => {
                    self.visit_root(root, &mut cursor.pending, eye, &mut visible)?;
                    false
                }
                Visit::Node { node, prefetch } => self.visit_node(
                    node,
                    prefetch,
                    main_color,
                    cursor,
                    &mut visible,
                    &mut previous,
                    &mut visit,
                )?,
                Visit::Prefetch(node) if self.any_visible_slab(node, &mut visible) => {
                    let distance = HlodDistance::to_bounds(eye, self.nodes[&node].bounds)?;
                    visit(self.candidate(node, ForestDiscoveryIntent::Prefetch, distance))
                }
                Visit::Prefetch(_) => false,
            };
            report.admitted += usize::from(admitted);
        }
        report.truncated = !cursor.pending.is_empty();
        Ok(report)
    }

    /// Nominate stable roots using only the directional caster footprint and
    /// the packed page summaries. This order deliberately differs from the
    /// nearest-first appearance scan. A dense off-eye root can feed the same
    /// canonical model bank as a color eye.
    pub(crate) fn query_directional(
        &self,
        cursor: &mut ForestDiscoveryCursor,
        eye: [f32; 3],
        budget: ForestDiscoveryBudget,
        mut visible: impl FnMut(Bounds) -> bool,
        mut visit: impl FnMut(ForestDiscoveryCandidate, u64),
    ) -> Result<ForestDiscoveryQuery, WorldError> {
        if !eye.into_iter().all(f32::is_finite) {
            return Err(WorldError::Invalid(
                "forest discovery eye must be finite".into(),
            ));
        }
        if cursor.eye != eye
            || cursor
                .identity
                .as_ref()
                .is_none_or(|id| !Arc::ptr_eq(id, &self.cursor_identity))
        {
            cursor.pending.clear();
            cursor.identity = Some(self.cursor_identity.clone());
            cursor.eye = eye;
        }
        if cursor.pending.is_empty() && !self.roots.is_empty() {
            cursor.pending.push(Visit::Bounds(0));
        }
        let mut report = ForestDiscoveryQuery::default();
        while report.visited < budget.max_visits && report.admitted < budget.max_candidates {
            let Some(Visit::Bounds(index)) = cursor.pending.pop() else {
                break;
            };
            let root = &self.roots[index];
            report.visited += 1;
            if !visible(root.bounds) {
                continue;
            }
            match root.kind {
                RootKind::Branch { left, right } => {
                    let priority = |i: usize| self.roots[i].heaviest_rows;
                    let [first, second] = if priority(left) >= priority(right) {
                        [left, right]
                    } else {
                        [right, left]
                    };
                    cursor
                        .pending
                        .extend([Visit::Bounds(second), Visit::Bounds(first)]);
                }
                RootKind::Root(node) => {
                    // Mixed shards contribute an upper bound for ranking only.
                    // Require at least one slab far enough even for the leaf
                    // policy. Exact rows and eligibility come from the packets.
                    let mut rows = 0u64;
                    for slab in slab_nodes(node).filter_map(|node| self.nodes.get(&node)) {
                        if visible(slab.bounds) {
                            let distance = HlodDistance::to_bounds(eye, slab.bounds)?;
                            if self
                                .bands
                                .band(HlodLevel::Cell128)
                                .wants_proxy(distance, false)
                            {
                                rows = rows.saturating_add(slab.rows_upper_bound);
                            }
                        }
                    }
                    if rows != 0 {
                        let distance = HlodDistance::to_bounds(eye, root.bounds)?;
                        visit(
                            self.candidate(node, ForestDiscoveryIntent::Current, distance),
                            rows,
                        );
                        report.admitted += 1;
                    }
                }
            }
        }
        report.truncated = !cursor.pending.is_empty();
        Ok(report)
    }

    /// Nominate a wider tier when its occupied slabs have current stock
    /// pages. Instanced tiers also require all slabs to intersect the caster
    /// prism. Regional depth is clipped by the physical projection.
    /// Emit smaller choices for the shared work grant and
    /// for regions where only some branches can currently be replaced.
    /// Discovery has no physical receipt for a new proxy. The draw consumer
    /// owns the exit band for a confirmed incumbent.
    fn directional_subtrees(
        &self,
        root: HlodNode,
        eye: [f32; 3],
        max_rows: u64,
        regional: bool,
        mut visible: impl FnMut(Bounds) -> bool,
        mut ready: impl FnMut(PlacementPageId) -> bool,
        mut visit: impl FnMut(ForestDiscoveryCandidate, u64),
    ) {
        let mut slabs = BTreeMap::new();
        for slab in slab_nodes(root) {
            let Some(source) = self.nodes.get(&slab) else {
                continue;
            };
            let current = (regional || visible(source.bounds))
                && self.shards[source.shards.clone()]
                    .iter()
                    .copied()
                    .all(&mut ready);
            slabs.insert(slab, current);
        }

        let mut pending = vec![root];
        while let Some(node) = pending.pop() {
            let Some(source) = self.nodes.get(&node) else {
                continue;
            };
            if !visible(source.bounds) {
                continue;
            }
            let Ok(distance) = HlodDistance::to_bounds(eye, source.bounds) else {
                continue;
            };
            // A canonical 256 m slab also supplies the lower 128 m tier.
            let level = if regional {
                HlodLevel::Cell256
            } else if node.level() == HlodLevel::Cell256 {
                HlodLevel::Cell128
            } else {
                node.level()
            };
            if source.rows_upper_bound <= max_rows
                && self.bands.band(level).wants_proxy(distance, false)
                && slab_nodes(node).all(|slab| slabs.get(&slab).copied().unwrap_or(true))
            {
                visit(
                    self.candidate(node, ForestDiscoveryIntent::Current, distance),
                    source.rows_upper_bound,
                );
            }
            if node.level() > HlodLevel::Cell256 {
                pending.extend(node.children().expect("an upper forest tier has children"));
            }
        }
    }

    fn visit_root(
        &self,
        index: usize,
        pending: &mut Vec<Visit>,
        eye: [f32; 3],
        visible: &mut impl FnMut(Bounds) -> bool,
    ) -> Result<(), WorldError> {
        let root = &self.roots[index];
        match root.kind {
            RootKind::Branch { left, right } if visible(root.bounds) => {
                let left_distance = HlodDistance::to_bounds(eye, self.roots[left].bounds)?;
                let right_distance = HlodDistance::to_bounds(eye, self.roots[right].bounds)?;
                let [near, far] = if left_distance <= right_distance {
                    [left, right]
                } else {
                    [right, left]
                };
                pending.extend([Visit::Bounds(far), Visit::Bounds(near)]);
            }
            RootKind::Root(node) => pending.push(Visit::Node {
                node,
                prefetch: false,
            }),
            _ => {}
        }
        Ok(())
    }

    fn visit_node(
        &self,
        node: HlodNode,
        prefetch: bool,
        main_color: bool,
        cursor: &mut ForestDiscoveryCursor,
        visible: &mut impl FnMut(Bounds) -> bool,
        previous: &mut impl FnMut(HlodNode) -> HlodCoverage,
        visit: &mut impl FnMut(ForestDiscoveryCandidate) -> bool,
    ) -> Result<bool, WorldError> {
        let source = &self.nodes[&node];
        if !visible(source.bounds) {
            return Ok(false);
        }
        let distance = HlodDistance::to_bounds(cursor.eye, source.bounds)?;
        // Ask for the geometric preference assuming both representations could
        // be prepared. These local receipts never leave discovery.
        let preferred =
            self.bands
                .select(node, distance, previous(node), |_| HlodCoverageReadiness {
                    current: self.request,
                    receipt: Some(HlodCoverageReceipt::Complete(self.request)),
                });
        let spatial = preferred.frontier.coverage() == HlodCoverage::Proxy;
        let regional = main_color
            && self
                .regional
                .and_then(|bands| bands.band(node.level()))
                .is_some_and(|band| band.wants_proxy(distance, false));
        let proxy = spatial || regional;
        let canonical = node.level() == HlodLevel::Cell256;
        if !prefetch && !proxy && !canonical && preferred.prefetch == Some(HlodCoverage::Proxy) {
            cursor.pending.push(Visit::Prefetch(node));
        }
        if !canonical
            && (!spatial || !prefetch && preferred.prefetch == Some(HlodCoverage::Children))
        {
            self.push_children(node, proxy || prefetch, cursor.eye, &mut cursor.pending)?;
        }
        if !canonical && (!proxy || !self.any_visible_slab(node, visible)) {
            return Ok(false);
        }
        let intent = if prefetch {
            ForestDiscoveryIntent::Prefetch
        } else if proxy {
            ForestDiscoveryIntent::Current
        } else {
            ForestDiscoveryIntent::Near
        };
        Ok(visit(self.candidate(node, intent, distance)))
    }

    fn push_children(
        &self,
        node: HlodNode,
        prefetch: bool,
        eye: [f32; 3],
        pending: &mut Vec<Visit>,
    ) -> Result<(), WorldError> {
        let mut ranked = [None; 4];
        let mut len = 0;
        for child in node
            .children()
            .expect("coarse forest node has four children")
        {
            if let Some(source) = self.nodes.get(&child) {
                ranked[len] = Some((HlodDistance::to_bounds(eye, source.bounds)?, child));
                len += 1;
            }
        }
        ranked[..len]
            .sort_unstable_by(|left, right| left.partial_cmp(right).expect("finite distance"));
        pending.extend(
            ranked[..len]
                .iter()
                .rev()
                .flatten()
                .map(|&(_, node)| Visit::Node { node, prefetch }),
        );
        Ok(())
    }

    fn any_visible_slab(&self, node: HlodNode, visible: &mut impl FnMut(Bounds) -> bool) -> bool {
        // A sparse parent may graze the view between occupied canonical cells.
        slab_nodes(node).any(|slab| {
            self.nodes
                .get(&slab)
                .is_some_and(|source| visible(source.bounds))
        })
    }

    fn candidate(
        &self,
        node: HlodNode,
        intent: ForestDiscoveryIntent,
        distance: HlodDistance,
    ) -> ForestDiscoveryCandidate {
        let source = &self.nodes[&node];
        ForestDiscoveryCandidate {
            node,
            bounds: source.bounds,
            distance,
            intent,
        }
    }
}

fn slab_nodes(node: HlodNode) -> impl Iterator<Item = HlodNode> {
    let (direct, lower) = match node.level() {
        HlodLevel::Cell256 => (Some(node), [None; 4]),
        HlodLevel::Cell512 => (None, [node.children(), None, None, None]),
        HlodLevel::Cell1024 => (
            None,
            node.children()
                .expect("forest root has children")
                .map(HlodNode::children),
        ),
        HlodLevel::Cell128 => unreachable!("128 m leaves use the canonical packet split"),
    };
    direct
        .into_iter()
        .chain(lower.into_iter().flatten().flatten())
}

fn build_roots(input: &mut [(HlodNode, Bounds, u64)], output: &mut Vec<RootEntry>) -> usize {
    let index = output.len();
    let bounds = input
        .iter()
        .map(|&(_, bounds, _)| bounds)
        .reduce(union)
        .expect("nonempty root branch");
    output.push(RootEntry {
        bounds,
        heaviest_rows: input.iter().map(|entry| entry.2).max().unwrap(),
        kind: RootKind::Root(input[0].0),
    });
    if input.len() > 1 {
        let axis = if span(bounds, 0) >= span(bounds, 2) {
            0
        } else {
            2
        };
        let middle = input.len() / 2;
        input.select_nth_unstable_by(middle, |&(a, a_bounds, _), &(b, b_bounds, _)| {
            center(a_bounds, axis)
                .total_cmp(&center(b_bounds, axis))
                .then(a.cmp(&b))
        });
        let (left, right) = input.split_at_mut(middle);
        let left = build_roots(left, output);
        let right = build_roots(right, output);
        output[index].kind = RootKind::Branch { left, right };
    }
    index
}

fn span(bounds: Bounds, axis: usize) -> f64 {
    f64::from(bounds.max[axis]) - f64::from(bounds.min[axis])
}

fn center(bounds: Bounds, axis: usize) -> f64 {
    (f64::from(bounds.max[axis]) + f64::from(bounds.min[axis])) * 0.5
}

fn union(a: Bounds, b: Bounds) -> Bounds {
    Bounds {
        min: std::array::from_fn(|axis| a.min[axis].min(b.min[axis])),
        max: std::array::from_fn(|axis| a.max[axis].max(b.max[axis])),
    }
}

fn overflow() -> WorldError {
    WorldError::Invalid("forest discovery metadata exceeds its addressable size".into())
}

#[cfg(test)]
mod tests;
