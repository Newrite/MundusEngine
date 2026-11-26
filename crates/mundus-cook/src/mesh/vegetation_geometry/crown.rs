use std::collections::{HashMap, HashSet};
use std::error::Error;

use glam::{DVec3, Vec3};
use image::Rgba;
use meshopt::{DecodePosition, SimplifyOptions};
use mundus_world::{MeshGeometry, MeshVertex};

use super::{
    FoliageTexture, OpaqueCrown, coverage, interpolate, interpolate_uv, positions, triangles, uvs,
};

mod atlas;
pub(in crate::mesh) mod far;
mod surface;

pub(super) fn generate(
    detail: &MeshGeometry,
    reference: &MeshGeometry,
    texture: &FoliageTexture<'_>,
    cutoff: f64,
    tangents: bool,
) -> Result<Option<OpaqueCrown>, Box<dyn Error>> {
    let Some(grid) = Grid::sample(detail, texture, cutoff) else {
        return Ok(None);
    };
    let projection = coverage::Projection::new(detail);
    let mask = coverage::Mask { texture, cutoff };
    let detailed = projection.measure(detail, Some(mask));
    let authored = projection.measure(reference, Some(mask));
    let authored_quality = detailed.compare(&authored);
    let reference_triangles = reference.indices.len() / 3;
    let budget = reference_triangles.saturating_mul(2);
    if budget < 8 {
        return Ok(None);
    }

    let (positions, indices) = surface::extract(&grid);
    let mut selection = CandidateSelection {
        projection: &projection,
        detailed: &detailed,
        authored: &authored_quality,
        reference_triangles,
        budget,
        best: None,
    };
    for target in [reference_triangles, budget] {
        let indices = meshopt::simplify_decoder(
            &indices,
            &positions,
            target * 3,
            0.10,
            SimplifyOptions::Prune,
            None,
        );
        selection.consider(&positions, indices);
    }
    // A small set of support polyhedra is also a candidate. Empty groups and
    // disconnected gaps stay empty instead of wrapping a single crown hull.
    let (positions, indices) = surface::proxy(&grid, budget);
    selection.consider(&positions, indices);
    let Some((_, mesh, footprint)) = selection.best else {
        return Ok(None);
    };
    let error_m = projection.silhouette_error_m(&authored, &footprint);
    let atlas = atlas::Atlas::bake(&grid);
    let geometry = shade(mesh, atlas.projection, tangents)?;
    Ok(Some(OpaqueCrown {
        geometry,
        color: atlas.image,
        error_m,
    }))
}

struct CandidateSelection<'a> {
    projection: &'a coverage::Projection,
    detailed: &'a coverage::Footprints,
    authored: &'a coverage::Metrics,
    reference_triangles: usize,
    budget: usize,
    best: Option<(f64, MeshGeometry, coverage::Footprints)>,
}

impl CandidateSelection<'_> {
    fn consider(&mut self, positions: &[Position], indices: Vec<u32>) {
        let indices: Vec<_> = indices
            .chunks_exact(3)
            .filter(|i| {
                let [a, b, c] = [i[0], i[1], i[2]].map(|i| positions[i as usize].0.as_dvec3());
                (b - a).cross(c - a).length_squared() > 0.0
            })
            .flatten()
            .copied()
            .collect();
        let triangles = indices.len() / 3;
        if triangles == 0 || triangles > self.budget {
            return;
        }
        let mesh = MeshGeometry {
            vertices: positions
                .iter()
                .map(|p| MeshVertex {
                    position: p.0.to_array(),
                    normal: [0.0, 1.0, 0.0],
                    uv: [0.0; 2],
                })
                .collect(),
            indices,
            tangents: Vec::new(),
            skin: None,
        };
        let footprint = self.projection.measure(&mesh, None);
        let measured = self.detailed.compare(&footprint);
        let coverage_ratio =
            measured.candidate_pixels as f64 / measured.reference_pixels.max(1) as f64;
        let area_ratio = measured.candidate_area / self.authored.candidate_area.max(f64::EPSILON);
        let index_ratio = triangles as f64 / self.reference_triangles as f64;
        if measured.mean_iou < (self.authored.mean_iou * 0.88).max(0.47)
            || measured.worst_iou < (self.authored.worst_iou * 0.72).max(0.28)
            || !(0.64..=1.30).contains(&coverage_ratio)
            || area_ratio > 1.25 - 0.35 * index_ratio
        {
            return;
        }
        let score =
            measured.mean_iou + measured.worst_iou * 0.25 - 0.06 * index_ratio - 0.10 * area_ratio;
        if self
            .best
            .as_ref()
            .is_none_or(|(previous, ..)| score > *previous)
        {
            self.best = Some((score, mesh, footprint));
        }
    }
}

fn shade(
    mesh: MeshGeometry,
    atlas: atlas::Projection,
    tangents: bool,
) -> Result<MeshGeometry, Box<dyn Error>> {
    let mut normals = vec![DVec3::ZERO; mesh.vertices.len()];
    let mut charts = Vec::with_capacity(mesh.indices.len() / 3);
    for triangle in mesh.indices.chunks_exact(3) {
        let [a, b, c] = [triangle[0], triangle[1], triangle[2]]
            .map(|i| Vec3::from_array(mesh.vertices[i as usize].position).as_dvec3());
        let normal = (b - a).cross(c - a);
        for &index in triangle {
            normals[index as usize] += normal;
        }
        charts.push((atlas::chart(normal), normal.normalize()));
    }
    let mut vertices = Vec::new();
    let mut indices = Vec::with_capacity(mesh.indices.len());
    let mut seams = HashMap::new();
    for (triangle, (chart, face_normal)) in mesh.indices.chunks_exact(3).zip(charts) {
        for &index in triangle {
            let key = (index, chart);
            let i = match seams.get(&key) {
                Some(&index) => index,
                None => {
                    let i = u32::try_from(vertices.len())?;
                    let mut vertex = mesh.vertices[index as usize];
                    vertex.normal = normals[index as usize]
                        .try_normalize()
                        .filter(|normal| normal.dot(face_normal) > 0.05)
                        .unwrap_or(face_normal)
                        .as_vec3()
                        .to_array();
                    vertex.uv = atlas.uv(chart, Vec3::from_array(vertex.position).as_dvec3());
                    vertices.push(vertex);
                    seams.insert(key, i);
                    i
                }
            };
            indices.push(i);
        }
    }
    super::super::compact(&vertices, indices, None, tangents)
}

#[derive(Clone, Copy)]
struct Position(Vec3);

impl DecodePosition for Position {
    fn decode_position(&self) -> [f32; 3] {
        self.0.to_array()
    }
}

#[derive(Clone, Copy, Default)]
struct Sample {
    color: [f64; 3],
    weight: f64,
}

impl Sample {
    fn is_set(self) -> bool {
        self.weight > 0.0
    }

    fn add(&mut self, color: [f64; 3], weight: f64) {
        self.weight += weight;
        for (sum, value) in self.color.iter_mut().zip(color) {
            *sum += value * weight;
        }
    }

    fn rgba(self) -> Rgba<u8> {
        let encode = |value: f64| {
            let value = (value / self.weight).clamp(0.0, 1.0);
            let srgb = if value <= 0.003_130_8 {
                value * 12.92
            } else {
                1.055 * value.powf(1.0 / 2.4) - 0.055
            };
            (srgb * 255.0).round() as u8
        };
        let [r, g, b] = self.color.map(encode);
        Rgba([r, g, b, 255])
    }
}

struct Grid {
    size: [usize; 3],
    min: DVec3,
    extent: DVec3,
    samples: Vec<Sample>,
}

impl Grid {
    fn sample(detail: &MeshGeometry, texture: &FoliageTexture<'_>, cutoff: f64) -> Option<Self> {
        let mut min = DVec3::splat(f64::INFINITY);
        let mut max = DVec3::splat(f64::NEG_INFINITY);
        for vertex in &detail.vertices {
            let p = Vec3::from_array(vertex.position).as_dvec3();
            min = min.min(p);
            max = max.max(p);
        }
        let extent = max - min;
        if !extent.is_finite() || extent.min_element() <= extent.max_element() * 0.002 {
            return None;
        }
        // A resolution bound controls per-asset work and approximates the
        // features that remain visible at the distant LOD transition.
        let longest = 23.0;
        let cells = extent / extent.max_element() * longest;
        let size = cells
            .ceil()
            .to_array()
            .map(|size| (size as usize).max(3) + 1);
        let mut grid = Self {
            size,
            min,
            extent,
            samples: vec![Sample::default(); size.iter().product()],
        };
        let mut seen = HashSet::new();
        for triangle in triangles(detail) {
            let mut key = triangle.map(|v| {
                let [x, y, z] = v.position;
                let [u, v] = v.uv;
                [x, y, z, u, v].map(f32::to_bits)
            });
            key.sort_unstable();
            if seen.insert(key) {
                grid.splat(positions(triangle), uvs(triangle), texture, cutoff);
            }
        }
        let occupied = grid.samples.iter().filter(|s| s.is_set()).count();
        (occupied >= 4).then_some(grid)
    }

    fn splat(
        &mut self,
        p: [DVec3; 3],
        uv: [glam::DVec2; 3],
        texture: &FoliageTexture<'_>,
        cutoff: f64,
    ) {
        let last = DVec3::from_array(self.size.map(|n| (n - 1) as f64));
        let p = p.map(|p| (p - self.min) / self.extent * last);
        let area = (p[1] - p[0]).cross(p[2] - p[0]).length();
        if area <= f64::EPSILON {
            return;
        }
        let edge = [
            (p[1] - p[0]).length(),
            (p[2] - p[1]).length(),
            (p[0] - p[2]).length(),
        ]
        .into_iter()
        .fold(0.0, f64::max);
        let divisions = (edge * 3.0).ceil() as usize;
        let weight = area / ((divisions + 1) * (divisions + 2) / 2) as f64;
        for y in 0..=divisions {
            for x in 0..=divisions - y {
                let weights =
                    DVec3::new((divisions - x - y) as f64, x as f64, y as f64) / divisions as f64;
                let uv = interpolate_uv(uv, weights);
                let Some((rgb, alpha)) = texture.visible_color(uv, cutoff) else {
                    continue;
                };
                let [x, y, z] = interpolate(p, weights)
                    .round()
                    .clamp(DVec3::ONE, last - DVec3::ONE)
                    .to_array()
                    .map(|value| value as usize);
                let index = self.index([x, y, z]);
                self.samples[index].add(rgb, weight * alpha.max(f64::EPSILON));
            }
        }
    }

    fn index(&self, [x, y, z]: [usize; 3]) -> usize {
        (z * self.size[1] + y) * self.size[0] + x
    }

    fn position(&self, p: DVec3) -> Position {
        let fractions = p / DVec3::from_array(self.size.map(|n| (n - 1) as f64));
        Position((self.min + self.extent * fractions).as_vec3())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn occupancy_and_opaque_color_exclude_the_transparent_half_of_cross_cards() {
        let mut vertices = Vec::new();
        for along_y in [true, false] {
            for [u, v] in [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]] {
                let (position, normal) = if along_y {
                    ([u, v, 0.25], Vec3::Z)
                } else {
                    ([u, 0.75, v], Vec3::NEG_Y)
                };
                vertices.push(MeshVertex {
                    position,
                    normal: normal.to_array(),
                    uv: [u, v],
                });
            }
        }
        let source = MeshGeometry {
            vertices,
            indices: vec![0, 1, 2, 0, 2, 3, 4, 5, 6, 4, 6, 7],
            tangents: Vec::new(),
            skin: None,
        };
        let rgba = [255, 0, 0, 0, 0, 118, 0, 255];
        let texture = FoliageTexture {
            width: 2,
            height: 1,
            rgba: &rgba,
        };
        let grid = Grid::sample(&source, &texture, 0.8).expect("occupied leaf samples");
        for (positions, indices) in [surface::extract(&grid), surface::proxy(&grid, 80)] {
            assert!(positions.iter().all(|p| p.0.x > 0.58));
            let volume = indices
                .chunks_exact(3)
                .map(|triangle| {
                    let [a, b, c] = [triangle[0], triangle[1], triangle[2]]
                        .map(|i| positions[i as usize].0.as_dvec3());
                    a.dot(b.cross(c))
                })
                .sum::<f64>()
                / 6.0;
            assert!(volume > 0.0, "surface normals must be outward");
        }
        let atlas = atlas::Atlas::bake(&grid);
        assert!(
            atlas
                .image
                .pixels()
                .all(|pixel| pixel.0 == [0, 118, 0, 255])
        );

        let invisible = FoliageTexture {
            width: 1,
            height: 1,
            rgba: &rgba[..4],
        };
        assert!(Grid::sample(&source, &invisible, 0.8).is_none());
    }
}
