//! Deterministic orthographic coverage probes over source geometry and mip-zero alpha.

use std::cmp::Reverse;
use std::error::Error;
use std::f64::consts::TAU;

use glam::DVec2;
use mundus_world::hlod::forest_geometry::ForestGeometryCoverage;
use mundus_world::{MeshGeometry, MeshVertex};

use crate::mesh::FoliageMask;

const SIDE: usize = 48;
const WORDS: usize = (SIDE * SIDE).div_ceil(u64::BITS as usize);
const AZIMUTHS: usize = 8;
const PITCHES: [f64; 2] = [0.0, 30.0];
const VIEWS: usize = AZIMUTHS * PITCHES.len();

pub(super) struct Analysis {
    pub order: Vec<usize>,
    masks: Vec<Vec<u64>>,
    source: Vec<u64>,
}

impl Analysis {
    pub fn coverage(&self, count: usize) -> ForestGeometryCoverage {
        let mut selected = vec![0; self.source.len()];
        for &part in &self.order[..count] {
            union(&mut selected, &self.masks[part]);
        }
        coverage(&self.source, &selected)
    }
}

pub(super) fn compare(
    source: &MeshGeometry,
    candidate: &[u32],
    alpha: Option<&FoliageMask>,
    max_working_bytes: u64,
) -> Result<ForestGeometryCoverage, Box<dyn Error>> {
    check_working_bytes(source.vertices.len(), 0, alpha, max_working_bytes)?;
    let mut source_mask = vec![0; VIEWS * WORDS];
    let mut candidate_mask = vec![0; VIEWS * WORDS];
    for (address, yaw, pitch) in views() {
        let projected = project(&source.vertices, yaw, pitch)?;
        for (indices, mask) in [
            (source.indices.as_slice(), &mut source_mask),
            (candidate, &mut candidate_mask),
        ] {
            raster_triangles(
                &source.vertices,
                &projected,
                indices,
                alpha,
                &mut mask[address..address + WORDS],
            );
        }
    }
    Ok(coverage(&source_mask, &candidate_mask))
}

pub(super) fn exact() -> ForestGeometryCoverage {
    ForestGeometryCoverage {
        views: VIEWS,
        pixels_per_axis: SIDE,
        worst_iou_with_source_lod2: 1.0,
        mean_iou_with_source_lod2: 1.0,
    }
}

fn coverage(source: &[u64], candidate: &[u64]) -> ForestGeometryCoverage {
    let mut minimum = 1.0_f64;
    let mut sum = 0.0;
    for (reference, result) in source
        .chunks_exact(WORDS)
        .zip(candidate.chunks_exact(WORDS))
    {
        let (intersection, union) =
            reference
                .iter()
                .zip(result)
                .fold((0u32, 0u32), |(intersection, union), (&a, &b)| {
                    (
                        intersection + (a & b).count_ones(),
                        union + (a | b).count_ones(),
                    )
                });
        let iou = if union == 0 {
            1.0
        } else {
            f64::from(intersection) / f64::from(union)
        };
        minimum = minimum.min(iou);
        sum += iou;
    }
    ForestGeometryCoverage {
        worst_iou_with_source_lod2: minimum,
        mean_iou_with_source_lod2: sum / VIEWS as f64,
        ..exact()
    }
}

pub(super) fn analyze(
    vertices: &[MeshVertex],
    components: &[Vec<u32>],
    alpha: Option<&FoliageMask>,
    first: Option<usize>,
    max_retained_components: usize,
    max_working_bytes: u64,
) -> Result<Analysis, Box<dyn Error>> {
    check_working_bytes(vertices.len(), components.len(), alpha, max_working_bytes)?;
    let mut masks = vec![vec![0; VIEWS * WORDS]; components.len()];
    for (address, yaw, pitch) in views() {
        let projected = project(vertices, yaw, pitch)?;
        for (component, mask) in components.iter().zip(&mut masks) {
            raster_triangles(
                vertices,
                &projected,
                component,
                alpha,
                &mut mask[address..address + WORDS],
            );
        }
    }
    let mut source = vec![0; VIEWS * WORDS];
    for mask in &masks {
        union(&mut source, mask);
    }
    let order = rank(&masks, &source, first, max_retained_components);
    Ok(Analysis {
        order,
        masks,
        source,
    })
}

fn check_working_bytes(
    vertices: usize,
    components: usize,
    alpha: Option<&FoliageMask>,
    max_working_bytes: u64,
) -> Result<(), Box<dyn Error>> {
    let mask_bytes = (VIEWS * WORDS * size_of::<u64>()) as u64;
    let working_bytes = (components as u64)
        .saturating_mul(mask_bytes + size_of::<Vec<u64>>() as u64)
        .saturating_add(2 * mask_bytes)
        .saturating_add((vertices as u64).saturating_mul(size_of::<[f64; 2]>() as u64))
        .saturating_add(alpha.map_or(0, FoliageMask::byte_len));
    if working_bytes > max_working_bytes {
        return Err("forest LOD silhouette probes exceed the asset analysis grant".into());
    }
    Ok(())
}

fn views() -> impl Iterator<Item = (usize, f64, f64)> {
    PITCHES.into_iter().enumerate().flat_map(|(row, pitch)| {
        (0..AZIMUTHS).map(move |yaw| {
            (
                (row * AZIMUTHS + yaw) * WORDS,
                yaw as f64 * TAU / AZIMUTHS as f64,
                pitch.to_radians(),
            )
        })
    })
}

fn raster_triangles(
    vertices: &[MeshVertex],
    projected: &[[f64; 2]],
    indices: &[u32],
    alpha: Option<&FoliageMask>,
    mask: &mut [u64],
) {
    for &[a, b, c] in indices.as_chunks::<3>().0 {
        let corners = [a, b, c].map(|id| id as usize);
        let points = corners.map(|index| projected[index]);
        let uvs = corners.map(|index| vertices[index].uv.map(f64::from));
        raster(points, uvs, alpha, mask);
    }
}

fn rank(masks: &[Vec<u64>], source: &[u64], first: Option<usize>, count: usize) -> Vec<usize> {
    let mut selected = vec![false; masks.len()];
    let mut union_mask = vec![0u64; VIEWS * WORDS];
    let source_pixels: Vec<_> = source
        .chunks_exact(WORDS)
        .map(|view| {
            view.iter()
                .map(|word| word.count_ones())
                .sum::<u32>()
                .max(1)
        })
        .collect();
    let mut order = Vec::with_capacity(count);
    let mut next = first;
    while order.len() < count {
        let part = next
            .take()
            .or_else(|| {
                masks
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| !selected[*i])
                    .max_by_key(|(i, mask)| {
                        (
                            coverage_score(mask, &union_mask, &source_pixels),
                            Reverse(*i),
                        )
                    })
                    .map(|(i, _)| i)
            })
            .expect("an unselected forest component exists");
        selected[part] = true;
        order.push(part);
        union(&mut union_mask, &masks[part]);
    }
    order
}

fn coverage_score(part: &[u64], kept: &[u64], source_pixels: &[u32]) -> (u32, u32) {
    part.chunks_exact(WORDS)
        .zip(kept.chunks_exact(WORDS))
        .zip(source_pixels)
        .map(|((part, kept), &source)| {
            let retained = part
                .iter()
                .zip(kept)
                .map(|(&part, &kept)| (part | kept).count_ones())
                .sum::<u32>();
            // Compare relative coverage across views, including sparse crown views.
            (u64::from(retained) * 1_000_000 / u64::from(source)) as u32
        })
        .fold((u32::MAX, 0), |(worst, total), view| {
            (worst.min(view), total + view)
        })
}
fn union(destination: &mut [u64], source: &[u64]) {
    for (accumulated, bits) in destination.iter_mut().zip(source) {
        *accumulated |= *bits;
    }
}

fn project(vertices: &[MeshVertex], yaw: f64, pitch: f64) -> Result<Vec<[f64; 2]>, Box<dyn Error>> {
    let (yaw_sine, yaw_cosine) = yaw.sin_cos();
    let (pitch_sine, pitch_cosine) = pitch.sin_cos();
    let mut points = Vec::with_capacity(vertices.len());
    let mut min = [f64::INFINITY; 2];
    let mut max = [f64::NEG_INFINITY; 2];
    for vertex in vertices {
        let [x, y, z] = vertex.position.map(f64::from);
        let point = [
            x * yaw_cosine + z * yaw_sine,
            y * pitch_cosine + (-x * yaw_sine + z * yaw_cosine) * pitch_sine,
        ];
        for axis in 0..2 {
            min[axis] = min[axis].min(point[axis]);
            max[axis] = max[axis].max(point[axis]);
        }
        points.push(point);
    }
    let width = (max[0] - min[0]).max(max[1] - min[1]);
    if !width.is_finite() || width <= 0.0 {
        return Err("forest LOD mesh has an invalid projected extent".into());
    }
    let scale = (SIDE - 2) as f64 / width;
    for point in &mut points {
        for axis in 0..2 {
            point[axis] = (point[axis] - (min[axis] + max[axis]) * 0.5) * scale + SIDE as f64 * 0.5;
        }
    }
    Ok(points)
}

fn edge(a: [f64; 2], b: [f64; 2], point: [f64; 2]) -> f64 {
    (point[0] - a[0]) * (b[1] - a[1]) - (point[1] - a[1]) * (b[0] - a[0])
}

fn raster(
    points: [[f64; 2]; 3],
    uvs: [[f64; 2]; 3],
    alpha: Option<&FoliageMask>,
    mask: &mut [u64],
) {
    let area = edge(points[0], points[1], points[2]);
    if area.abs() < 1e-10 {
        return;
    }
    let extent = |axis: usize| {
        let lo = points[0][axis].min(points[1][axis]).min(points[2][axis]);
        let hi = points[0][axis].max(points[1][axis]).max(points[2][axis]);
        (lo.floor() as usize).min(SIDE)..(hi.ceil() as usize).min(SIDE)
    };
    let columns = extent(0);
    for y in extent(1) {
        for x in columns.clone() {
            let point = [x as f64 + 0.5, y as f64 + 0.5];
            let weight = [
                edge(points[1], points[2], point) / area,
                edge(points[2], points[0], point) / area,
                edge(points[0], points[1], point) / area,
            ];
            if weight.into_iter().any(|w| w < 0.0) {
                continue;
            }
            let uv = std::array::from_fn(|axis| {
                weight[0] * uvs[0][axis] + weight[1] * uvs[1][axis] + weight[2] * uvs[2][axis]
            });
            if alpha.is_some_and(|alpha| !alpha.contains(DVec2::from_array(uv))) {
                continue;
            }
            let bit = y * SIDE + x;
            mask[bit / u64::BITS as usize] |= 1 << (bit % u64::BITS as usize);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silhouette_raster_uses_mip_alpha_at_the_material_cutoff() {
        let points = [[0.0, 0.0], [2.0, 0.0], [0.0, 2.0]];
        let uvs = [[0.5; 2]; 3];
        let sample = |opacity| {
            let alpha = FoliageMask::new([1, 1], 0.5, vec![0, 0, 0, opacity]);
            let mut mask = [0; WORDS];
            raster(points, uvs, Some(&alpha), &mut mask);
            mask[0] & 1 != 0
        };
        assert!(!sample(127));
        assert!(sample(128));
    }
}
