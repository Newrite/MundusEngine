use crate::texture::{CullingVolume, SubjectBounds};
use bevy::{math::DVec3, prelude::Vec3};
use std::{num::NonZeroUsize, ops::Range};

pub(crate) struct PlacementSubject {
    pub bounds: SubjectBounds,
    pub texture: Option<usize>,
    pub mesh: Option<usize>,
}

/// One median-split BVH for each texture/mesh pair. Only the ordinal array is reordered, so render metadata can keep
/// indexing subjects by their original placement ordinal.
pub(crate) struct PlacementIndex {
    subjects: Vec<PlacementSubject>,
    ordinals: Vec<usize>,
    nodes: Vec<Node>,
    pub(super) groups: Vec<PlacementGroup>,
}

pub(super) struct PlacementGroup {
    pub texture: Option<usize>,
    pub mesh: Option<usize>,
    root: usize,
    ordinals: Range<usize>,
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
        #[cfg(test)]
        {
            if let Some((old, size)) = layout::BUILD.get() {
                if old {
                    let tree = layout::old::PlacementIndex::new_at(subjects, size);
                    layout::OLD_ROOM.set(Some(tree));
                    return Self::new_at(Vec::new(), size);
                }
                return Self::new_at(subjects, size);
            }
        }
        Self::new_at(subjects, 8)
    }

    pub(super) fn new_at(subjects: Vec<PlacementSubject>, size: usize) -> Self {
        let mut index = Self {
            ordinals: (0..subjects.len())
                .filter(|&i| subjects[i].texture.is_some() || subjects[i].mesh.is_some())
                .collect(),
            subjects,
            nodes: Vec::new(),
            groups: Vec::new(),
        };
        let slots = |s: &PlacementSubject| (s.texture, s.mesh);
        index
            .ordinals
            .sort_unstable_by_key(|&i| slots(&index.subjects[i]));
        let mut start = 0;
        while start < index.ordinals.len() {
            let (texture, mesh) = slots(&index.subjects[index.ordinals[start]]);
            let len = index.ordinals[start..]
                .partition_point(|&i| slots(&index.subjects[i]) == (texture, mesh));
            index.groups.push(PlacementGroup {
                texture,
                mesh,
                root: index.nodes.len(),
                ordinals: start..start + len,
            });
            index.build(start..start + len, size);
            start += len;
        }
        index
    }

    fn build(&mut self, range: Range<usize>, size: usize) -> ([Vec3; 2], f64, Vec3) {
        let empty = [Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY)];
        let union = |a: [Vec3; 2], b: [Vec3; 2]| [a[0].min(b[0]), a[1].max(b[1])];
        let node = self.nodes.len();
        self.nodes.push(Node {
            bounds: empty,
            max_diameter: 0.0,
            max_widths: Vec3::ZERO,
            right: None,
        });
        let ordinals = &mut self.ordinals[range.clone()];
        let (bounds, max_diameter, max_widths) = if ordinals.len() <= size {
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
            let mid = range.start + half;
            let (left, left_diameter, left_widths) = self.build(range.start..mid, size);
            self.nodes[node].right = NonZeroUsize::new(self.nodes.len());
            let (right, right_diameter, right_widths) = self.build(mid..range.end, size);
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
        &self.subjects[ordinal]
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
                &self.ordinals[group.ordinals.clone()],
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
        ordinals: &[usize],
        bound: &impl Fn(usize) -> (f64, u32),
        best: &mut u32,
        pixels: &mut impl FnMut(&SubjectBounds) -> Option<u32>,
    ) {
        let node = &self.nodes[i];
        let Some(right) = node.right else {
            for &ordinal in ordinals {
                if let Some(size) = pixels(&self.subject(ordinal).bounds) {
                    *best = (*best).max(size);
                }
            }
            return;
        };
        let (left_ordinals, right_ordinals) = ordinals.split_at(ordinals.len() / 2);
        // Check the second child against the improved maximum after visiting the nearer one.
        let (left_depth, left_upper) = bound(i + 1);
        let (right_depth, right_upper) = bound(right.get());
        let mut children = [
            (i + 1, left_upper, left_ordinals),
            (right.get(), right_upper, right_ordinals),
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
    #[cfg(test)]
    pub(super) fn observed(
        &self,
        group: &PlacementGroup,
        volume: Option<&CullingVolume>,
        mut best: u32,
        events: &std::cell::RefCell<Vec<(u8, usize)>>,
        mut pixels: impl FnMut(&SubjectBounds) -> Option<u32>,
    ) -> u32 {
        let bound = |i: usize| {
            events.borrow_mut().push((0, i));
            let node = &self.nodes[i];
            volume.map_or((0.0, u32::MAX), |v| {
                v.pixel_bound(node.bounds, node.max_diameter, node.max_widths)
            })
        };
        if bound(group.root).1 > best {
            self.walk(
                events,
                group.root,
                &self.ordinals[group.ordinals.clone()],
                &bound,
                &mut best,
                &mut pixels,
            );
        }
        best
    }

    #[cfg(test)]
    fn walk(
        &self,
        events: &std::cell::RefCell<Vec<(u8, usize)>>,
        i: usize,
        ordinals: &[usize],
        bound: &impl Fn(usize) -> (f64, u32),
        best: &mut u32,
        pixels: &mut impl FnMut(&SubjectBounds) -> Option<u32>,
    ) {
        events.borrow_mut().push((1, i));
        let node = &self.nodes[i];
        let Some(right) = node.right else {
            events.borrow_mut().push((2, i));
            for &ordinal in ordinals {
                events.borrow_mut().push((3, ordinal));
                if let Some(size) = pixels(&self.subject(ordinal).bounds) {
                    *best = (*best).max(size);
                }
            }
            return;
        };
        let (left_ordinals, right_ordinals) = ordinals.split_at(ordinals.len() / 2);
        // Check the second child against the improved maximum after visiting the nearer one.
        let (left_depth, left_upper) = bound(i + 1);
        let (right_depth, right_upper) = bound(right.get());
        let mut children = [
            (i + 1, left_upper, left_ordinals),
            (right.get(), right_upper, right_ordinals),
        ];
        if left_depth > right_depth {
            children.swap(0, 1);
        }
        for (child, upper, members) in children {
            if upper > *best {
                self.walk(events, child, members, bound, best, pixels);
            }
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(super) mod layout;
