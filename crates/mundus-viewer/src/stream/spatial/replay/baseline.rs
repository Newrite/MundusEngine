//! Test-only diameter index and projector from f39faed; both arms read the same subjects.
use crate::texture::{CullingVolume, SubjectBounds};
use bevy::prelude::Vec3;
use std::ops::Range;

use super::PlacementSubject;

/// One median-split BVH for each texture/mesh pair. Only the ordinal array is reordered, so render metadata can keep
/// indexing subjects by their original placement ordinal.
pub(crate) struct PlacementIndex<'a> {
    subjects: &'a [PlacementSubject],
    pub(super) ordinals: Vec<usize>,
    pub(super) nodes: Vec<Node>,
    pub(super) groups: Vec<PlacementGroup>,
}

pub(super) struct PlacementGroup {
    pub texture: Option<usize>,
    pub mesh: Option<usize>,
    root: usize,
}

pub(super) struct Node {
    bounds: [Vec3; 2],
    max_diameter: f64,
    leaf: Range<usize>,
    // Left child immediately follows its parent.
    right: usize,
}

impl<'a> PlacementIndex<'a> {
    pub(crate) fn new(subjects: &'a [PlacementSubject]) -> Self {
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
            });
            index.build(start..start + len);
            start += len;
        }
        index
    }

    fn build(&mut self, range: Range<usize>) -> ([Vec3; 2], f64) {
        const LEAF_SIZE: usize = 16;
        let empty = [Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY)];
        let union = |a: [Vec3; 2], b: [Vec3; 2]| [a[0].min(b[0]), a[1].max(b[1])];
        let node = self.nodes.len();
        self.nodes.push(Node {
            bounds: empty,
            max_diameter: 0.0,
            leaf: 0..0,
            right: 0,
        });
        let ordinals = &mut self.ordinals[range.clone()];
        let (bounds, max_diameter) = if ordinals.len() <= LEAF_SIZE {
            self.nodes[node].leaf = range;
            ordinals
                .iter()
                .fold((empty, 0.0_f64), |(bounds, diameter), &i| {
                    let limits = self.subjects[i].bounds.world_bounds();
                    let diagonal = limits[1].as_dvec3().distance(limits[0].as_dvec3());
                    (union(bounds, limits), diameter.max(diagonal))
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
            let (left, left_diameter) = self.build(range.start..mid);
            self.nodes[node].right = self.nodes.len();
            let (right, right_diameter) = self.build(mid..range.end);
            (union(left, right), left_diameter.max(right_diameter))
        };
        self.nodes[node].bounds = bounds;
        self.nodes[node].max_diameter = max_diameter;
        (bounds, max_diameter)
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
                v.replay_diameter_bound(node.bounds, node.max_diameter)
            })
        };
        if bound(group.root).1 > best {
            self.search(group.root, &bound, &mut best, &mut pixels);
        }
        best
    }

    fn search(
        &self,
        i: usize,
        bound: &impl Fn(usize) -> (f64, u32),
        best: &mut u32,
        pixels: &mut impl FnMut(&SubjectBounds) -> Option<u32>,
    ) {
        let node = &self.nodes[i];
        if !node.leaf.is_empty() {
            for &ordinal in &self.ordinals[node.leaf.clone()] {
                if let Some(size) = pixels(&self.subject(ordinal).bounds) {
                    *best = (*best).max(size);
                }
            }
            return;
        }
        // Check the second child against the improved maximum after visiting the nearer one.
        let (left_depth, left_upper) = bound(i + 1);
        let (right_depth, right_upper) = bound(node.right);
        let mut children = [(i + 1, left_upper), (node.right, right_upper)];
        if left_depth > right_depth {
            children.swap(0, 1);
        }
        for (child, upper) in children {
            if upper > *best {
                self.search(child, bound, best, pixels);
            }
        }
    }
}

use crate::texture::TextureView;
use std::collections::HashMap;
/// One high-water mark per view. Mesh presence at zero pixels pins the room's coarse tier.
#[derive(Default)]
pub(crate) struct ViewPixels {
    pub main: Option<u32>,
    pub portal: Option<u32>,
}

impl ViewPixels {
    fn get(&self, main: bool) -> u32 {
        (if main { self.main } else { self.portal }).unwrap_or_default()
    }

    fn add(&mut self, main: bool, pixels: u32) {
        let field = if main {
            &mut self.main
        } else {
            &mut self.portal
        };
        *field = Some(field.unwrap_or_default().max(pixels));
    }
}

#[derive(Default)]
pub(crate) struct PlacementDemand {
    pub textures: HashMap<usize, ViewPixels>,
    pub meshes: HashMap<usize, ViewPixels>,
}

impl PlacementDemand {
    fn project(&mut self, index: &PlacementIndex, view: &TextureView, main: bool, meshes: bool) {
        let volume = view.culling_volume();
        for group in &index.groups {
            let mesh = group.mesh.filter(|_| meshes);
            let texture_floor = group
                .texture
                .map(|s| self.textures.get(&s).map_or(0, |p| p.get(main)));
            let mesh_floor = mesh.map(|s| self.meshes.get(&s).map_or(0, |p| p.get(main)));
            let Some(floor) = texture_floor.into_iter().chain(mesh_floor).min() else {
                continue;
            };
            let pixels = index.maximum(group, volume.as_ref(), floor, |bounds| view.pixels(bounds));
            if pixels == floor {
                continue;
            }
            if let Some(slot) = group.texture {
                self.textures.entry(slot).or_default().add(main, pixels);
            }
            if let Some(slot) = mesh {
                self.meshes.entry(slot).or_default().add(main, pixels);
            }
        }
    }
}
#[cfg(test)]
impl PlacementDemand {
    pub(super) fn replay_main(&mut self, index: &PlacementIndex, view: &TextureView) {
        self.meshes.clear();
        self.textures.clear();
        for g in &index.groups {
            if let Some(slot) = g.mesh {
                self.meshes.entry(slot).or_default().add(true, 0);
            }
        }
        self.project(index, view, true, true);
    }
}
