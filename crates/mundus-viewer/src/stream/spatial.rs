use crate::texture::{CullingVolume, SubjectBounds};
use bevy::{math::DVec3, prelude::Vec3};
use std::{num::NonZeroUsize, ops::Range};

pub(crate) struct PlacementSubject {
    pub bounds: SubjectBounds,
    pub texture: Option<usize>,
    pub mesh: Option<usize>,
}

/// One median-split BVH for each texture/mesh pair. Each leaf scans contiguous
/// subjects, with an inverse permutation for render metadata's placement ordinals.
pub(crate) struct PlacementIndex {
    subjects: Vec<PlacementSubject>,
    subject_positions: Vec<usize>,
    nodes: Vec<Node>,
    pub(super) groups: Vec<PlacementGroup>,
}

pub(super) struct PlacementGroup {
    pub texture: Option<usize>,
    pub mesh: Option<usize>,
    root: usize,
    subjects: Range<usize>,
}

struct Node {
    bounds: [Vec3; 2],
    max_diameter: f64,
    max_widths: Vec3,
    // An internal node's left child immediately follows it.
    right: Option<NonZeroUsize>,
}

impl PlacementIndex {
    pub(crate) fn new(subjects: Vec<PlacementSubject>) -> Self {
        let mut ordinals: Vec<_> = (0..subjects.len())
            .filter(|&i| subjects[i].texture.is_some() || subjects[i].mesh.is_some())
            .collect();
        let mut index = Self {
            subject_positions: Vec::new(),
            subjects,
            nodes: Vec::new(),
            groups: Vec::new(),
        };
        let slots = |s: &PlacementSubject| (s.texture, s.mesh);
        ordinals.sort_unstable_by_key(|&i| slots(&index.subjects[i]));
        let mut start = 0;
        while start < ordinals.len() {
            let (texture, mesh) = slots(&index.subjects[ordinals[start]]);
            let len = ordinals[start..]
                .partition_point(|&i| slots(&index.subjects[i]) == (texture, mesh));
            index.groups.push(PlacementGroup {
                texture,
                mesh,
                root: index.nodes.len(),
                subjects: start..start + len,
            });
            index.build(&mut ordinals[start..start + len]);
            start += len;
        }
        index.subject_positions = order_subjects(&mut index.subjects, ordinals);
        index
    }

    fn build(&mut self, ordinals: &mut [usize]) -> ([Vec3; 2], f64, Vec3) {
        const LEAF_SIZE: usize = 4;
        let empty = [Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY)];
        let union = |a: [Vec3; 2], b: [Vec3; 2]| [a[0].min(b[0]), a[1].max(b[1])];
        let node = self.nodes.len();
        self.nodes.push(Node {
            bounds: empty,
            max_diameter: 0.0,
            max_widths: Vec3::ZERO,
            right: None,
        });
        let (bounds, max_diameter, max_widths) = if ordinals.len() <= LEAF_SIZE {
            let (bounds, diameter, widths) = ordinals.iter().fold(
                (empty, 0.0_f64, DVec3::ZERO),
                |(bounds, diameter, widths), &i| {
                    let limits = self.subjects[i].bounds.world_bounds();
                    let span = limits[1].as_dvec3() - limits[0].as_dvec3();
                    (
                        union(bounds, limits),
                        diameter.max(span.length()),
                        widths.max(span),
                    )
                },
            );
            // Widen once after measuring rounded world corners in f64. Ancestors
            // only take componentwise maxima of these already enclosing widths.
            let widths = Vec3::from_array(widths.as_vec3().to_array().map(f32::next_up));
            (bounds, diameter, widths)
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
            let (left_ordinals, right_ordinals) = ordinals.split_at_mut(half);
            let (left, left_diameter, left_widths) = self.build(left_ordinals);
            self.nodes[node].right = NonZeroUsize::new(self.nodes.len());
            let (right, right_diameter, right_widths) = self.build(right_ordinals);
            (
                union(left, right),
                left_diameter.max(right_diameter),
                left_widths.max(right_widths),
            )
        };
        self.nodes[node].bounds = bounds;
        self.nodes[node].max_diameter = max_diameter;
        self.nodes[node].max_widths = max_widths;
        (bounds, max_diameter, max_widths)
    }

    pub(crate) fn subject(&self, ordinal: usize) -> &PlacementSubject {
        &self.subjects[self.subject_positions[ordinal]]
    }

    pub(super) fn maximum(
        &self,
        group: &PlacementGroup,
        volume: Option<&CullingVolume>,
        mut best: u32,
        mut pixels: impl FnMut(&SubjectBounds) -> Option<u32>,
    ) -> u32 {
        let bound = |i: usize| {
            let node = &self.nodes[i];
            volume.map_or((0.0, u32::MAX), |v| {
                v.pixel_bound(node.bounds, node.max_diameter, node.max_widths)
            })
        };
        if bound(group.root).1 > best {
            self.search(
                group.root,
                &self.subjects[group.subjects.clone()],
                &bound,
                &mut best,
                &mut pixels,
            );
        }
        best
    }

    fn search(
        &self,
        i: usize,
        subjects: &[PlacementSubject],
        bound: &impl Fn(usize) -> (f64, u32),
        best: &mut u32,
        pixels: &mut impl FnMut(&SubjectBounds) -> Option<u32>,
    ) {
        let node = &self.nodes[i];
        let Some(right) = node.right else {
            for subject in subjects {
                if let Some(size) = pixels(&subject.bounds) {
                    *best = (*best).max(size);
                }
            }
            return;
        };
        let (left_subjects, right_subjects) = subjects.split_at(subjects.len() / 2);
        // Check the second child against the improved maximum after visiting the nearer one.
        let (left_depth, left_upper) = bound(i + 1);
        let (right_depth, right_upper) = bound(right.get());
        let mut children = [
            (i + 1, left_upper, left_subjects),
            (right.get(), right_upper, right_subjects),
        ];
        if left_depth > right_depth {
            children.swap(0, 1);
        }
        for (child, upper, members) in children {
            if upper > *best {
                self.search(child, members, bound, best, pixels);
            }
        }
    }
}

fn order_subjects(subjects: &mut [PlacementSubject], mut ordinals: Vec<usize>) -> Vec<usize> {
    if ordinals.is_empty() {
        return (0..subjects.len()).collect();
    }
    ordinals.reserve_exact(subjects.len() - ordinals.len());
    #[cfg(test)]
    locality_replay::PERMUTATION_BYTES.set(ordinals.capacity() * size_of::<usize>());
    let mut subject_positions = vec![usize::MAX; subjects.len()];
    for (position, &ordinal) in ordinals.iter().enumerate() {
        subject_positions[ordinal] = position;
    }
    if ordinals.len() < subjects.len() {
        // Unindexed subjects follow the leaves in their original placement order.
        for (ordinal, position) in subject_positions.iter_mut().enumerate() {
            if *position == usize::MAX {
                *position = ordinals.len();
                ordinals.push(ordinal);
            }
        }
    }
    // Move each subject and its destination together. Every swap puts one
    // subject in its final position without moving an already placed subject.
    for position in 0..subjects.len() {
        while subject_positions[position] != position {
            let destination = subject_positions[position];
            subjects.swap(position, destination);
            subject_positions.swap(position, destination);
        }
    }
    // The swaps consumed the destinations. Restore the original ordinal lookup.
    for (position, ordinal) in ordinals.into_iter().enumerate() {
        subject_positions[ordinal] = position;
    }
    subject_positions
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(super) mod compact4;
#[cfg(test)]
mod locality_replay;
