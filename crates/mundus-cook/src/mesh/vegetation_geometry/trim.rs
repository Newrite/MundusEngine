use std::collections::HashMap;
use std::error::Error;

use glam::{DVec2, DVec3, Vec3};
use mundus_world::{MeshGeometry, MeshVertex};

use super::{FoliageTexture, coverage, interpolate, positions, triangles, uvs};

const SUPPORT_GRID: usize = 32;

pub(super) fn generate(
    source: &MeshGeometry,
    texture: &FoliageTexture<'_>,
    cutoff: f64,
    tangents: bool,
) -> Result<Option<MeshGeometry>, Box<dyn Error>> {
    let support = Support::new(texture, cutoff);
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    let mut before = 0.0;
    let mut after = 0.0;
    // Atlas-mapped cards often repeat the same UV triangles in many
    // orientations, including the reverse winding on double-sided cards.
    let mut footprints = HashMap::new();
    for triangle in triangles(source) {
        let p = positions(triangle);
        let area = (p[1] - p[0]).cross(p[2] - p[0]).length();
        let uv = uvs(triangle);
        let uv_area = edge(uv[0], uv[1], uv[2]);
        before += area;
        if uv_area.abs() < 1e-12
            || uv
                .iter()
                .any(|p| p.min_element() < 0.0 || p.max_element() > 1.0)
        {
            append(&triangle, &mut vertices, &mut indices)?;
            after += area;
            continue;
        }
        let mut key = uv.map(|p| [p.x.to_bits(), p.y.to_bits()]);
        key.sort_unstable();
        let uncached;
        let hull = if footprints.len() < 2048 || footprints.contains_key(&key) {
            footprints.entry(key).or_insert_with(|| support.clip(uv))
        } else {
            uncached = support.clip(uv);
            &uncached
        };
        for corners in (1..hull.len().saturating_sub(1)).map(|i| {
            let mut corners = [hull[0], hull[i], hull[i + 1]];
            if uv_area < 0.0 {
                corners.swap(1, 2);
            }
            corners
        }) {
            let fraction = (edge(corners[0], corners[1], corners[2]) / uv_area).abs();
            if fraction <= 1e-9 {
                continue;
            }
            let clipped = corners.map(|q| interpolate_vertex(triangle, p, uv, uv_area, q));
            append(&clipped, &mut vertices, &mut indices)?;
            after += area * fraction;
        }
    }
    // Treat additional primitives as meaningful work even when most pixels
    // originally fell in blank parts of the cards.
    let growth = (indices.len() as f64 / source.indices.len() as f64 - 1.0).max(0.0);
    let required_saving = 0.14 + 0.10 * growth;
    if indices.is_empty() || before == 0.0 || 1.0 - after / before < required_saving {
        return Ok(None);
    }
    let (vertex_count, remap) = meshopt::generate_vertex_remap(&vertices, Some(&indices));
    let indices = meshopt::remap_index_buffer(Some(&indices), indices.len(), &remap);
    let vertices = meshopt::remap_vertex_buffer(&vertices, vertex_count, &remap);
    let geometry = super::super::compact(&vertices, indices, None, tangents)?;
    let metrics = coverage::compare(source, &geometry, coverage::Mask { texture, cutoff }, true);
    let fragment_work_gain = metrics.candidate_area + metrics.reference_area * 0.02
        < metrics.reference_area * (1.0 - required_saving);
    Ok(
        (metrics.mean_iou >= 0.97 && metrics.worst_iou >= 0.92 && fragment_work_gain)
            .then_some(geometry),
    )
}

fn append(
    triangle: &[MeshVertex; 3],
    vertices: &mut Vec<MeshVertex>,
    indices: &mut Vec<u32>,
) -> Result<(), Box<dyn Error>> {
    let index = u32::try_from(
        vertices
            .len()
            .checked_add(2)
            .ok_or("trim vertex overflow")?,
    )? - 2;
    vertices.extend_from_slice(triangle);
    indices.extend_from_slice(&[index, index + 1, index + 2]);
    Ok(())
}

fn interpolate_vertex(
    triangle: [MeshVertex; 3],
    p: [DVec3; 3],
    uv: [DVec2; 3],
    uv_area: f64,
    q: DVec2,
) -> MeshVertex {
    let weights = DVec3::new(
        edge(uv[1], uv[2], q) / uv_area,
        edge(uv[2], uv[0], q) / uv_area,
        edge(uv[0], uv[1], q) / uv_area,
    )
    .max(DVec3::ZERO);
    let weights = weights / weights.element_sum();
    let blended = interpolate(
        triangle.map(|vertex| Vec3::from_array(vertex.normal).as_dvec3()),
        weights,
    );
    let normal = blended
        .try_normalize()
        .unwrap_or_else(|| Vec3::from_array(triangle[weights.max_position()].normal).as_dvec3());
    let position =
        interpolate(p, weights).clamp(p[0].min(p[1]).min(p[2]), p[0].max(p[1]).max(p[2]));
    MeshVertex {
        position: position.as_vec3().to_array(),
        normal: normal.as_vec3().to_array(),
        uv: q.as_vec2().to_array(),
    }
}

fn edge(a: DVec2, b: DVec2, p: DVec2) -> f64 {
    (b - a).perp_dot(p - a)
}

struct Support {
    cells: [[bool; SUPPORT_GRID]; SUPPORT_GRID],
}

impl Support {
    fn new(texture: &FoliageTexture<'_>, cutoff: f64) -> Self {
        let mut cells = [[false; SUPPORT_GRID]; SUPPORT_GRID];
        let coord = |pixel: i64, extent: u32| {
            let lower = (pixel - 1).max(0) as u64 * SUPPORT_GRID as u64 / u64::from(extent);
            let upper = (pixel + 2) as u64 * SUPPORT_GRID as u64 / u64::from(extent);
            lower as usize..=(upper as usize).min(SUPPORT_GRID - 1)
        };
        for (i, pixel) in texture.rgba.chunks_exact(4).enumerate() {
            if f64::from(pixel[3]) < cutoff * 255.0 {
                continue;
            }
            let width = texture.width as usize;
            for y in coord((i / width) as i64, texture.height) {
                for x in coord((i % width) as i64, texture.width) {
                    cells[y][x] = true;
                }
            }
        }
        // Add one coarse cell to retain bilinear and nearby mip footprints.
        let mut expanded = cells;
        for (y, row) in cells.iter().enumerate() {
            for (x, &occupied) in row.iter().enumerate() {
                if occupied {
                    let x_range = x.saturating_sub(1)..=(x + 1).min(SUPPORT_GRID - 1);
                    for row in &mut expanded[y.saturating_sub(1)..=(y + 1).min(SUPPORT_GRID - 1)] {
                        row[x_range.clone()].fill(true);
                    }
                }
            }
        }
        Self { cells: expanded }
    }

    fn clip(&self, triangle: [DVec2; 3]) -> Vec<DVec2> {
        let low = triangle[0].min(triangle[1]).min(triangle[2]);
        let high = triangle[0].max(triangle[1]).max(triangle[2]);
        let cell = |v: f64| ((v * SUPPORT_GRID as f64) as usize).min(SUPPORT_GRID - 1);
        let xs = cell(low.x)..=cell(high.x);
        let ys = cell(low.y)..=cell(high.y);
        let mut points = Vec::new();
        for y in ys {
            let mut x = *xs.start();
            while x <= *xs.end() {
                if !self.cells[y][x] {
                    x += 1;
                    continue;
                }
                let first = x;
                while x <= *xs.end() && self.cells[y][x] {
                    x += 1;
                }
                let uv = |v: usize| v as f64 / SUPPORT_GRID as f64;
                let mut polygon = triangle.to_vec();
                clip_edge(&mut polygon, |p| p.x - uv(first));
                clip_edge(&mut polygon, |p| uv(x) - p.x);
                clip_edge(&mut polygon, |p| p.y - uv(y));
                clip_edge(&mut polygon, |p| uv(y + 1) - p.y);
                points.extend(polygon);
            }
        }
        convex_hull(points)
    }
}

// Sutherland–Hodgman clipping against the half plane inside one support run.
fn clip_edge(polygon: &mut Vec<DVec2>, distance: impl Fn(DVec2) -> f64) {
    let Some(&last) = polygon.last() else { return };
    let mut previous = last;
    let mut previous_d = distance(previous);
    let input = std::mem::take(polygon);
    for point in input {
        let d = distance(point);
        if (d >= 0.0) != (previous_d >= 0.0) {
            polygon.push(previous.lerp(point, previous_d / (previous_d - d)));
        }
        if d >= 0.0 {
            polygon.push(point);
        }
        previous = point;
        previous_d = d;
    }
}

// Monotone chain. A conservative convex envelope retains internal mask holes
// without adding triangles for interior texel contours.
fn convex_hull(mut points: Vec<DVec2>) -> Vec<DVec2> {
    points.sort_unstable_by(|a, b| a.x.total_cmp(&b.x).then(a.y.total_cmp(&b.y)));
    points.dedup();
    if points.len() < 3 {
        return Vec::new();
    }
    fn append(hull: &mut Vec<DVec2>, p: DVec2, prefix: usize) {
        while hull.len() >= prefix + 2
            && edge(hull[hull.len() - 2], hull[hull.len() - 1], p) <= 1e-13
        {
            hull.pop();
        }
        hull.push(p);
    }
    let mut hull = Vec::new();
    for &p in &points {
        append(&mut hull, p, 0);
    }
    hull.pop();
    let prefix = hull.len();
    for &p in points.iter().rev() {
        append(&mut hull, p, prefix);
    }
    hull.pop();
    hull
}
