use crate::GrassPatch;
use std::{convert::Infallible, ops::ControlFlow};

type XzBounds = [[f32; 2]; 2];

const LEAF_CAPACITY: usize = 8;
// Large partial overlaps stream the authored list after using bounded scratch.
const QUERY_ORDINAL_LIMIT: usize = 4_096;

/// Immutable index over a room's validated, authored grass patches.
pub struct GrassPatchIndex {
    patches: Vec<GrassPatch>,
    ordinals: Box<[usize]>,
    nodes: Box<[Node]>,
    common_bounds: Option<XzBounds>,
}

struct Node {
    bounds: XzBounds,
    kind: NodeKind,
}

enum NodeKind {
    Leaf(std::ops::Range<usize>),
    // Depth-first layout puts the left child immediately after its parent.
    Branch { right: usize },
}

/// Reusable selection of grass patches for a page.
pub struct GrassPatchQuery<'a> {
    patches: &'a [GrassPatch],
    bounds: XzBounds,
    selection: PatchSelection,
}

enum PatchSelection {
    Empty,
    Authored,
    Indexed(Vec<usize>),
}

pub struct GrassPatchOverlap<'a> {
    pub patch: &'a GrassPatch,
    pub min: [f32; 2],
    pub max: [f32; 2],
    pub population: f64,
}

impl GrassPatchIndex {
    /// Retains patch order and sorts each terrain-material filter for lookup.
    pub fn new(mut patches: Vec<GrassPatch>) -> Self {
        for patch in &mut patches {
            patch.terrain_materials.sort_unstable();
        }

        let mut nodes = Vec::new();
        let mut ordinals = Vec::new();
        let mut common_bounds = None;
        if patches.len() > LEAF_CAPACITY {
            ordinals.extend(0..patches.len());
            build_nodes(&patches, &mut ordinals, 0, &mut nodes);

            // Dense queries can visit every patch directly in authored order.
            let (first, tail) = patches.split_first().expect("patches exceed leaf capacity");
            common_bounds = tail
                .iter()
                .try_fold([first.min, first.max], |common, patch| {
                    intersection(common, [patch.min, patch.max])
                });
        }

        Self {
            patches,
            ordinals: ordinals.into_boxed_slice(),
            nodes: nodes.into_boxed_slice(),
            common_bounds,
        }
    }

    /// Selects patches with positive-area overlap in authored order.
    pub fn clipped(&self, bounds: XzBounds) -> GrassPatchQuery<'_> {
        let selection = if bounds[0][0] < bounds[1][0] && bounds[0][1] < bounds[1][1] {
            match self.nodes.first() {
                Some(root)
                    if !self
                        .common_bounds
                        .is_some_and(|common| intersects(common, bounds))
                        && !contains(bounds, root.bounds) =>
                {
                    let mut matching = Vec::new();
                    if self
                        .try_visit_overlapping(0, bounds, &mut |ordinal| {
                            matching.push(ordinal);
                            if matching.len() == QUERY_ORDINAL_LIMIT {
                                ControlFlow::Break(())
                            } else {
                                ControlFlow::Continue(())
                            }
                        })
                        .is_break()
                    {
                        PatchSelection::Authored
                    } else {
                        matching.sort_unstable();
                        PatchSelection::Indexed(matching)
                    }
                }
                _ => PatchSelection::Authored,
            }
        } else {
            PatchSelection::Empty
        };
        GrassPatchQuery {
            patches: &self.patches,
            bounds,
            selection,
        }
    }

    /// Visits positive-area clips in spatial index order without allocating.
    pub fn for_each_clip(&self, bounds: XzBounds, mut visit: impl FnMut(GrassPatchOverlap<'_>)) {
        if !(bounds[0][0] < bounds[1][0] && bounds[0][1] < bounds[1][1]) {
            return;
        }
        if self.nodes.is_empty() {
            self.patches
                .iter()
                .filter_map(|patch| clipped_patch(patch, bounds))
                .for_each(visit);
        } else {
            let _ = self.try_visit_overlapping(0, bounds, &mut |ordinal| {
                if let Some(clip) = clipped_patch(&self.patches[ordinal], bounds) {
                    visit(clip);
                }
                ControlFlow::Continue(())
            });
        }
    }

    fn try_visit_overlapping(
        &self,
        node: usize,
        bounds: XzBounds,
        visit: &mut impl FnMut(usize) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let current = &self.nodes[node];
        if !intersects(current.bounds, bounds) {
            return ControlFlow::Continue(());
        }
        match &current.kind {
            NodeKind::Leaf(range) => {
                for &ordinal in &self.ordinals[range.clone()] {
                    let patch = &self.patches[ordinal];
                    if intersects([patch.min, patch.max], bounds) {
                        visit(ordinal)?;
                    }
                }
            }
            NodeKind::Branch { right } => {
                self.try_visit_overlapping(node + 1, bounds, visit)?;
                self.try_visit_overlapping(*right, bounds, visit)?;
            }
        }
        ControlFlow::Continue(())
    }
}

impl GrassPatchQuery<'_> {
    /// Sums candidate populations using the same authored order as generation.
    #[inline]
    pub fn total_population(&self) -> f64 {
        match self.try_fold(-0.0, |total, overlap| {
            ControlFlow::<Infallible, _>::Continue(total + overlap.population)
        }) {
            ControlFlow::Continue(total) => total,
            ControlFlow::Break(never) => match never {},
        }
    }

    /// Sums candidates up to a nonnegative reservation limit.
    #[inline]
    pub fn population_up_to(&self, limit: f64) -> f64 {
        match self.try_fold(-0.0, |total, overlap| {
            let total = total + overlap.population;
            if total >= limit {
                ControlFlow::Break(limit)
            } else {
                ControlFlow::Continue(total)
            }
        }) {
            ControlFlow::Continue(total) | ControlFlow::Break(total) => total,
        }
    }

    /// Visits positive-area clips in authored order without copying the query.
    #[inline]
    pub fn for_each<'a>(&'a self, mut visit: impl FnMut(GrassPatchOverlap<'a>)) {
        let _ = self.try_fold((), |(), overlap| {
            visit(overlap);
            ControlFlow::<Infallible, _>::Continue(())
        });
    }

    #[inline]
    fn try_fold<'a, A, B>(
        &'a self,
        initial: A,
        mut reduce: impl FnMut(A, GrassPatchOverlap<'a>) -> ControlFlow<B, A>,
    ) -> ControlFlow<B, A> {
        let clip_and_reduce = |acc, patch: &'a GrassPatch| match clipped_patch(patch, self.bounds) {
            Some(clip) => reduce(acc, clip),
            None => ControlFlow::Continue(acc),
        };
        match &self.selection {
            PatchSelection::Empty => ControlFlow::Continue(initial),
            PatchSelection::Authored => self.patches.iter().try_fold(initial, clip_and_reduce),
            PatchSelection::Indexed(ordinals) => ordinals
                .iter()
                .map(|&ordinal| &self.patches[ordinal])
                .try_fold(initial, clip_and_reduce),
        }
    }
}

#[inline]
fn clipped_patch(patch: &GrassPatch, bounds: XzBounds) -> Option<GrassPatchOverlap<'_>> {
    let [min, max] = intersection([patch.min, patch.max], bounds)?;
    let extent = |axis: usize| f64::from(max[axis]) - f64::from(min[axis]);
    Some(GrassPatchOverlap {
        patch,
        min,
        max,
        population: extent(0) * extent(1) * f64::from(patch.density),
    })
}

fn build_nodes(
    patches: &[GrassPatch],
    ordinals: &mut [usize],
    start: usize,
    nodes: &mut Vec<Node>,
) {
    let first = &patches[ordinals[0]];
    let mut bounds = [first.min, first.max];
    let center = |patch: &GrassPatch, axis: usize| patch.min[axis].midpoint(patch.max[axis]);
    let mut min_center = [center(first, 0), center(first, 1)];
    let mut max_center = min_center;
    for &ordinal in &ordinals[1..] {
        let patch = &patches[ordinal];
        for axis in 0..2 {
            bounds[0][axis] = bounds[0][axis].min(patch.min[axis]);
            bounds[1][axis] = bounds[1][axis].max(patch.max[axis]);
            let value = center(patch, axis);
            min_center[axis] = min_center[axis].min(value);
            max_center[axis] = max_center[axis].max(value);
        }
    }

    let node = nodes.len();
    nodes.push(Node {
        bounds,
        kind: NodeKind::Leaf(start..start + ordinals.len()),
    });
    if ordinals.len() > LEAF_CAPACITY {
        // Center spread keeps very wide patches from dictating the split axis.
        let span = |axis: usize| f64::from(max_center[axis]) - f64::from(min_center[axis]);
        let axis = usize::from(span(1) > span(0));
        let mid = ordinals.len() / 2;
        ordinals.select_nth_unstable_by(mid, |a, b| {
            center(&patches[*a], axis).total_cmp(&center(&patches[*b], axis))
        });
        let (left, right) = ordinals.split_at_mut(mid);
        build_nodes(patches, left, start, nodes);
        let right_node = nodes.len();
        build_nodes(patches, right, start + mid, nodes);
        nodes[node].kind = NodeKind::Branch { right: right_node };
    }
}

fn intersects([a_min, a_max]: XzBounds, [b_min, b_max]: XzBounds) -> bool {
    a_min[0] < b_max[0] && b_min[0] < a_max[0] && a_min[1] < b_max[1] && b_min[1] < a_max[1]
}

fn contains([a_min, a_max]: XzBounds, [b_min, b_max]: XzBounds) -> bool {
    a_min[0] <= b_min[0] && b_max[0] <= a_max[0] && a_min[1] <= b_min[1] && b_max[1] <= a_max[1]
}

#[inline]
fn intersection([a_min, a_max]: XzBounds, [b_min, b_max]: XzBounds) -> Option<XzBounds> {
    let min = std::array::from_fn(|axis| a_min[axis].max(b_min[axis]));
    let max = std::array::from_fn(|axis| a_max[axis].min(b_max[axis]));
    if (0..2).any(|axis| min[axis] >= max[axis]) {
        return None;
    }
    Some([min, max])
}
