use crate::texture::{SubjectBounds, TextureView};
use bevy::prelude::Vec3;
use std::ops::Range;

pub(crate) struct PlacementSubject {
    pub bounds: SubjectBounds,
    pub texture: Option<usize>,
    pub mesh: Option<usize>,
}

/// Median-split BVH. Only the ordinal array is reordered, so render metadata can keep
/// indexing subjects by their original placement ordinal.
pub(crate) struct PlacementIndex {
    subjects: Vec<PlacementSubject>,
    ordinals: Vec<usize>,
    nodes: Vec<Node>,
}

struct Node {
    bounds: [Vec3; 2],
    leaf: Range<usize>,
    // Nodes are in preorder. This skips the complete subtree with no traversal stack.
    after: usize,
}

impl PlacementIndex {
    pub(crate) fn new(subjects: Vec<PlacementSubject>) -> Self {
        let mut index = Self {
            ordinals: (0..subjects.len()).collect(),
            subjects,
            nodes: Vec::new(),
        };
        if !index.subjects.is_empty() {
            index.build(0..index.subjects.len());
        }
        index
    }

    fn build(&mut self, range: Range<usize>) -> [Vec3; 2] {
        const LEAF_SIZE: usize = 16;
        let empty = [Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY)];
        let union = |a: [Vec3; 2], b: [Vec3; 2]| [a[0].min(b[0]), a[1].max(b[1])];
        let node = self.nodes.len();
        self.nodes.push(Node {
            bounds: empty,
            leaf: 0..0,
            after: 0,
        });
        let ordinals = &mut self.ordinals[range.clone()];
        let bounds = if ordinals.len() <= LEAF_SIZE {
            self.nodes[node].leaf = range;
            ordinals.iter().fold(empty, |bounds, &i| {
                union(bounds, self.subjects[i].bounds.world_bounds())
            })
        } else {
            let [min, max] = ordinals.iter().fold(empty, |bounds, &i| {
                let center = self.subjects[i].bounds.center;
                union(bounds, [center, center])
            });
            let axis = (max - min).max_position();
            let half = ordinals.len() / 2;
            ordinals.select_nth_unstable_by(half, |&a, &b| {
                self.subjects[a].bounds.center[axis]
                    .total_cmp(&self.subjects[b].bounds.center[axis])
            });
            let mid = range.start + half;
            let left = self.build(range.start..mid);
            let right = self.build(mid..range.end);
            union(left, right)
        };
        self.nodes[node].bounds = bounds;
        self.nodes[node].after = self.nodes.len();
        bounds
    }

    pub(crate) fn subject(&self, ordinal: usize) -> &PlacementSubject {
        &self.subjects[ordinal]
    }

    fn for_each_candidate(&self, view: &TextureView, mut visit: impl FnMut(&PlacementSubject)) {
        let Some(volume) = view.culling_volume() else {
            self.subjects.iter().for_each(visit);
            return;
        };
        let mut cursor = 0;
        while let Some(node) = self.nodes.get(cursor) {
            if !volume.may_intersect(node.bounds) {
                cursor = node.after;
                continue;
            }
            for &ordinal in &self.ordinals[node.leaf.clone()] {
                visit(self.subject(ordinal));
            }
            cursor += 1;
        }
    }

    pub(crate) fn for_each_projected(
        &self,
        view: &TextureView,
        mut visitor: impl FnMut(&PlacementSubject, u32),
    ) {
        self.for_each_candidate(view, |subject| {
            if let Some(pixels) = view.pixels(&subject.bounds) {
                visitor(subject, pixels);
            }
        });
    }
}

#[cfg(test)]
mod tests;
