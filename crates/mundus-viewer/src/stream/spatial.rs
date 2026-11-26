use super::MaterialTextures;
use crate::texture::{CullingVolume, SubjectBounds};
use bevy::{
    math::DVec3,
    prelude::{Entity, Ray3d, Vec3},
};
use std::{num::NonZeroUsize, ops::Range};

#[derive(Clone, Copy)]
pub(crate) struct PlacementSubject {
    pub bounds: SubjectBounds,
    pub textures: MaterialTextures,
    pub mesh: Option<usize>,
}

/// One median-split BVH for each material texture set and mesh pair. Each leaf scans contiguous
/// subjects, with an inverse permutation for render metadata's placement ordinals.
pub(crate) struct PlacementIndex {
    subjects: Vec<PlacementSubject>,
    subject_positions: Vec<usize>,
    pick_ordinals: Option<Vec<usize>>,
    nodes: Vec<Node>,
    pub(super) groups: Vec<PlacementGroup>,
    pub(super) bounds: Option<[Vec3; 2]>,
}

pub(super) struct PlacementGroup {
    pub textures: MaterialTextures,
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
        Self::with_picking(subjects, false, None)
    }

    pub(super) fn authoring(subjects: Vec<PlacementSubject>) -> Self {
        Self::with_picking(subjects, true, None)
    }

    /// Build a filtered copy using the original group's and node counts as
    /// storage bounds. Removing subjects cannot add groups or increase the
    /// node count of a median-split tree with the same leaf size.
    pub(super) fn project(&self, kept: &[usize]) -> Self {
        let mut subjects = Vec::with_capacity(kept.len());
        subjects.extend(kept.iter().map(|&ordinal| *self.subject(ordinal)));
        Self::with_picking(subjects, false, Some(self))
    }

    /// Subject payload, positions, an ordering scratch vector, and the fixed
    /// source bounds on projected tree/group storage.
    pub(super) fn projection_peak_bytes(&self) -> Option<usize> {
        self.len()
            .checked_mul(size_of::<PlacementSubject>() + 2 * size_of::<usize>())?
            .checked_add(self.nodes.len().checked_mul(size_of::<Node>())?)?
            .checked_add(self.groups.len().checked_mul(size_of::<PlacementGroup>())?)
    }

    fn with_picking(
        subjects: Vec<PlacementSubject>,
        pickable: bool,
        source: Option<&Self>,
    ) -> Self {
        let indexed = (0..subjects.len())
            .filter(|&i| !subjects[i].textures.is_empty() || subjects[i].mesh.is_some());
        let mut ordinals = if source.is_some() {
            let mut ordinals = Vec::with_capacity(subjects.len());
            ordinals.extend(indexed);
            ordinals
        } else {
            indexed.collect()
        };
        let mut index = Self {
            subject_positions: Vec::new(),
            pick_ordinals: None,
            subjects,
            nodes: source.map_or_else(Vec::new, |index| Vec::with_capacity(index.nodes.len())),
            groups: source.map_or_else(Vec::new, |index| Vec::with_capacity(index.groups.len())),
            bounds: None,
        };
        let slots = |s: &PlacementSubject| (s.textures, s.mesh);
        ordinals.sort_unstable_by_key(|&i| slots(&index.subjects[i]));
        let mut start = 0;
        while start < ordinals.len() {
            let (textures, mesh) = slots(&index.subjects[ordinals[start]]);
            let len = ordinals[start..]
                .partition_point(|&i| slots(&index.subjects[i]) == (textures, mesh));
            index.groups.push(PlacementGroup {
                textures,
                mesh,
                root: index.nodes.len(),
                subjects: start..start + len,
            });
            index.build(&mut ordinals[start..start + len]);
            start += len;
        }
        if pickable && start < index.subjects.len() {
            // Preserve the existing demand groups and index the slotless primitives last.
            ordinals.reserve_exact(index.subjects.len() - start);
            ordinals.extend(
                index
                    .subjects
                    .iter()
                    .enumerate()
                    .filter(|(_, subject)| subject.textures.is_empty() && subject.mesh.is_none())
                    .map(|(ordinal, _)| ordinal),
            );
            index.groups.push(PlacementGroup {
                textures: MaterialTextures::default(),
                mesh: None,
                root: index.nodes.len(),
                subjects: start..ordinals.len(),
            });
            index.build(&mut ordinals[start..]);
        }
        index.bounds = index
            .groups
            .iter()
            .map(|group| index.nodes[group.root].bounds)
            .reduce(|a, b| [a[0].min(b[0]), a[1].max(b[1])]);
        index.subject_positions = order_subjects(&mut index.subjects, &mut ordinals);
        index.pick_ordinals = pickable.then_some(ordinals);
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

    pub(super) fn len(&self) -> usize {
        self.subjects.len()
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.subjects.capacity() * size_of::<PlacementSubject>()
            + self.subject_positions.capacity() * size_of::<usize>()
            + self
                .pick_ordinals
                .as_ref()
                .map_or(0, |ordinals| ordinals.capacity() * size_of::<usize>())
            + self.nodes.capacity() * size_of::<Node>()
            + self.groups.capacity() * size_of::<PlacementGroup>()
    }

    pub(super) fn is_pickable(&self) -> bool {
        self.pick_ordinals.is_some()
    }

    pub(super) fn pick_hit(&self, ray: Ray3d, max_distance: f32) -> Option<PlacementHit> {
        self.pick_hit_with(ray, max_distance, &mut || {})
    }

    #[cfg(test)]
    pub(super) fn pick(&self, ray: Ray3d, max_distance: f32) -> Option<usize> {
        self.pick_hit(ray, max_distance).map(|hit| hit.ordinal)
    }

    #[cfg(test)]
    fn pick_with(
        &self,
        ray: Ray3d,
        max_distance: f32,
        inspect: &mut impl FnMut(),
    ) -> Option<usize> {
        self.pick_hit_with(ray, max_distance, inspect)
            .map(|hit| hit.ordinal)
    }

    fn pick_hit_with(
        &self,
        ray: Ray3d,
        max_distance: f32,
        inspect: &mut impl FnMut(),
    ) -> Option<PlacementHit> {
        let ordinals = self.pick_ordinals.as_deref()?;
        if max_distance.is_nan()
            || max_distance < 0.0
            || !ray.origin.is_finite()
            || !ray.direction.is_finite()
        {
            return None;
        }
        let mut query = RayPick {
            index: self,
            ordinals,
            origin: ray.origin.as_dvec3(),
            direction: ray.direction.as_dvec3(),
            distance: f64::from(max_distance),
            ordinal: None,
            inspect,
        };
        for group in &self.groups {
            if query.node_entry(group.root).is_some() {
                query.search(group.root, group.subjects.clone());
            }
        }
        Some(PlacementHit {
            ordinal: query.ordinal?,
            distance: query.distance,
            draw_page: None,
        })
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

    pub(super) fn group_extent(&self, group: &PlacementGroup) -> ([Vec3; 2], f64) {
        let root = &self.nodes[group.root];
        (root.bounds, root.max_diameter)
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

pub(crate) struct PlacementHit {
    pub ordinal: usize,
    pub distance: f64,
    pub draw_page: Option<Entity>,
}

struct RayPick<'a, F> {
    index: &'a PlacementIndex,
    ordinals: &'a [usize],
    origin: DVec3,
    direction: DVec3,
    distance: f64,
    ordinal: Option<usize>,
    inspect: F,
}

impl<F: FnMut()> RayPick<'_, F> {
    fn entry(&self, [min, max]: [Vec3; 2]) -> Option<f64> {
        let mut entry = 0.0_f64;
        let mut exit = self.distance;
        for axis in 0..3 {
            let origin = self.origin[axis];
            let direction = self.direction[axis];
            let min = f64::from(min[axis]);
            let max = f64::from(max[axis]);
            if direction == 0.0 {
                if origin < min || origin > max {
                    return None;
                }
                continue;
            }
            let a = (min - origin) / direction;
            let b = (max - origin) / direction;
            entry = entry.max(a.min(b));
            exit = exit.min(a.max(b));
            if entry > exit {
                return None;
            }
        }
        Some(entry)
    }

    fn node_entry(&self, node: usize) -> Option<f64> {
        let bounds = self.index.nodes[node].bounds;
        if finite_bounds(bounds) {
            self.entry(bounds)
        } else {
            // A nonfinite subject can unbound its ancestors despite finite siblings.
            Some(0.0)
        }
    }

    fn search(&mut self, node: usize, subjects: Range<usize>) {
        let Some(right) = self.index.nodes[node].right else {
            for position in subjects {
                (self.inspect)();
                let bounds = self.index.subjects[position].bounds.world_bounds();
                if finite_bounds(bounds)
                    && let Some(distance) = self.entry(bounds)
                {
                    let ordinal = self.ordinals[position];
                    if distance < self.distance || self.ordinal.is_none_or(|best| ordinal < best) {
                        self.distance = distance;
                        self.ordinal = Some(ordinal);
                    }
                }
            }
            return;
        };
        let left = node + 1;
        let right = right.get();
        let mid = subjects.start + subjects.len() / 2;
        let mut children = [
            (self.node_entry(left), left, subjects.start..mid),
            (self.node_entry(right), right, mid..subjects.end),
        ];
        if children[0].0.unwrap_or(f64::INFINITY) > children[1].0.unwrap_or(f64::INFINITY) {
            children.swap(0, 1);
        }
        for (entry, child, members) in children {
            // Equal distances can still improve the authored ordinal.
            if entry.is_some_and(|entry| entry <= self.distance) {
                self.search(child, members);
            }
        }
    }
}

fn finite_bounds([min, max]: [Vec3; 2]) -> bool {
    min.is_finite() && max.is_finite()
}

fn order_subjects(subjects: &mut [PlacementSubject], ordinals: &mut Vec<usize>) -> Vec<usize> {
    if ordinals.is_empty() {
        return (0..subjects.len()).collect();
    }
    ordinals.reserve_exact(subjects.len() - ordinals.len());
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
    for (position, &ordinal) in ordinals.iter().enumerate() {
        subject_positions[ordinal] = position;
    }
    subject_positions
}

#[cfg(test)]
mod tests;
