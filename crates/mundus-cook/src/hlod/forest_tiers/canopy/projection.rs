use glam::{DVec2, DVec3};
use mundus_world::Bounds;
use mundus_world::hlod::forest_canopy::ForestCanopyMeshData;

use super::donors::{Alpha, Donor, transform};
use super::{ForestCanopyHoldout, Recipe};

pub(super) fn holdout(
    donors: &[Donor],
    mesh: &ForestCanopyMeshData,
    anchor: DVec3,
    bounds: Bounds,
    recipe: &Recipe,
    current: &impl Fn() -> bool,
) -> Option<ForestCanopyHoldout> {
    let mut min = DVec3::from_array(bounds.min.map(f64::from)) - anchor;
    let mut max = DVec3::from_array(bounds.max.map(f64::from)) - anchor;
    for &vertex in &mesh.positions {
        let vertex = DVec3::from_array(vertex.map(f64::from));
        min = min.min(vertex);
        max = max.max(vertex);
    }
    let mut worst = ForestCanopyHoldout::default();
    let mut work = recipe.max_projection_work.get();
    for (angle, &[azimuth, elevation]) in recipe.held_out_angles_degrees.iter().enumerate() {
        if !current() {
            return None;
        }
        let (sin_azimuth, cos_azimuth) = azimuth.to_radians().sin_cos();
        let (sin_elevation, cos_elevation) = elevation.to_radians().sin_cos();
        let toward_sun = DVec3::new(
            sin_azimuth * cos_elevation,
            sin_elevation,
            cos_azimuth * cos_elevation,
        );
        let right = DVec3::new(cos_azimuth, 0.0, -sin_azimuth);
        let up = toward_sun.cross(right);
        // Each held-out lattice is shifted independently of the occupancy grid.
        let phase = DVec2::new(
            (angle as f64 * 0.618 + 0.31).fract(),
            (angle as f64 * 0.414 + 0.67).fract(),
        );
        let lattice = Lattice::new(min, max, right, up, recipe, phase, &mut work)?;
        let mut source = vec![false; lattice.pixels()];
        let mut proxy = vec![false; lattice.pixels()];
        let mut vertices = Vec::new();
        for donor in donors {
            for &pose in &donor.poses {
                if !current() {
                    return None;
                }
                work = work.checked_sub(donor.vertices.len() as u64)?;
                let (rotation, translation) = transform(pose, anchor);
                vertices.clear();
                vertices.extend(
                    donor
                        .vertices
                        .iter()
                        .map(|vertex| lattice.project(translation + rotation * vertex.position)),
                );
                for &triangle in &donor.triangles {
                    let points = triangle.map(|index| vertices[index]);
                    let uvs = triangle.map(|index| donor.vertices[index].uv);
                    lattice.triangle(
                        points,
                        donor.alpha.as_ref().map(|alpha| (uvs, alpha)),
                        &mut source,
                        &mut work,
                    )?;
                }
            }
        }
        work = work.checked_sub(mesh.positions.len() as u64)?;
        vertices.clear();
        vertices.extend(
            mesh.positions
                .iter()
                .map(|v| lattice.project(DVec3::from_array(v.map(f64::from)))),
        );
        for face in mesh.indices.chunks_exact(3) {
            let points = [face[0], face[1], face[2]].map(|i| vertices[i as usize]);
            lattice.triangle(points, None, &mut proxy, &mut work)?;
        }
        let measurement = lattice.measure(&source, &proxy)?;
        worst.worst_missing_coverage = worst
            .worst_missing_coverage
            .max(measurement.worst_missing_coverage);
        worst.worst_added_coverage = worst
            .worst_added_coverage
            .max(measurement.worst_added_coverage);
        worst.worst_filled_gap_fraction = worst
            .worst_filled_gap_fraction
            .max(measurement.worst_filled_gap_fraction);
        worst.worst_receiver_coverage_rmse = worst
            .worst_receiver_coverage_rmse
            .max(measurement.worst_receiver_coverage_rmse);
    }
    Some(worst)
}

struct Lattice {
    right: DVec3,
    up: DVec3,
    spacing: f64,
    offset: DVec2,
    width: usize,
    height: usize,
}

impl Lattice {
    fn new(
        min: DVec3,
        max: DVec3,
        right: DVec3,
        up: DVec3,
        recipe: &Recipe,
        phase: DVec2,
        work: &mut u64,
    ) -> Option<Self> {
        let spacing = recipe.sample_spacing_meters;
        let center = (min + max) * 0.5;
        let half = (max - min) * 0.5;
        let midpoint = DVec2::new(center.dot(right), center.dot(up)) / spacing;
        let projected = DVec2::new(half.dot(right.abs()), half.dot(up.abs())) / spacing;
        let offset = (midpoint - projected).floor() - DVec2::ONE + phase;
        let axes = (((midpoint + projected).ceil() - offset).ceil()) + 2.0;
        if !axes.is_finite() || axes.min_element() <= 0.0 || axes.max_element() >= i32::MAX as f64 {
            return None;
        }
        let [width, height] = axes.to_array().map(|axis| axis as usize);
        let pixels = width.checked_mul(height)?;
        if pixels > recipe.max_raster_pixels.get() {
            return None;
        }
        *work = work.checked_sub(2 * pixels as u64)?;
        Some(Self {
            right,
            up,
            spacing,
            offset,
            width,
            height,
        })
    }

    fn pixels(&self) -> usize {
        self.width * self.height
    }

    fn project(&self, point: DVec3) -> DVec2 {
        DVec2::new(point.dot(self.right), point.dot(self.up)) / self.spacing - self.offset
    }

    fn triangle(
        &self,
        [a, b, c]: [DVec2; 3],
        mask: Option<([DVec2; 3], &Alpha)>,
        depth: &mut [bool],
        work: &mut u64,
    ) -> Option<()> {
        *work = work.checked_sub(1)?;
        let edge_u = b - a;
        let edge_v = c - a;
        let area = edge_u.perp_dot(edge_v);
        if area.abs() < 1e-12 {
            return Some(());
        }
        let min = a.min(b).min(c).ceil().max(DVec2::ZERO);
        let max = a.max(b).max(c).floor().min(DVec2::new(
            (self.width - 1) as f64,
            (self.height - 1) as f64,
        ));
        if min.x > max.x || min.y > max.y {
            return Some(());
        }
        let [min_x, min_y] = min.to_array().map(|value| value as usize);
        let [max_x, max_y] = max.to_array().map(|value| value as usize);
        *work = work.checked_sub((max_x - min_x + 1) as u64 * (max_y - min_y + 1) as u64)?;
        for y in min_y..=max_y {
            for x in min_x..=max_x {
                let written = &mut depth[y * self.width + x];
                if *written {
                    continue;
                }
                let point = DVec2::new(x as f64, y as f64) - a;
                let u = point.perp_dot(edge_v) / area;
                let v = edge_u.perp_dot(point) / area;
                if u < 0.0 || v < 0.0 || u + v > 1.0 {
                    continue;
                }
                if mask
                    .is_none_or(|([a, b, c], alpha)| alpha.contains(a + u * (b - a) + v * (c - a)))
                {
                    *written = true;
                }
            }
        }
        Some(())
    }

    fn measure(&self, source: &[bool], proxy: &[bool]) -> Option<ForestCanopyHoldout> {
        let mut source_covered = 0;
        let mut missing = 0;
        let mut added = 0;
        let mut active = 0;
        let mut filled_gaps = 0;
        let mut density_squared_error = 0.0;
        // Coarse receiver footprints measure density and persistent gaps rather
        // than treating point-sampled edge shifts as equal to lost canopy.
        for y_start in (0..self.height).step_by(4) {
            for x_start in (0..self.width).step_by(4) {
                let x_end = (x_start + 4).min(self.width);
                let y_end = (y_start + 4).min(self.height);
                let footprint_size = ((x_end - x_start) * (y_end - y_start)) as f64;
                let mut totals = [0; 2];
                for y in y_start..y_end {
                    for x in x_start..x_end {
                        let pixel = y * self.width + x;
                        let present = source[pixel];
                        let replacement = proxy[pixel];
                        totals[0] += u32::from(present);
                        totals[1] += u32::from(replacement);
                        missing += u32::from(present && !replacement);
                        added += u32::from(!present && replacement);
                    }
                }
                source_covered += totals[0];
                if totals != [0, 0] {
                    active += 1;
                    let [reference, replacement] = totals.map(|n| f64::from(n) / footprint_size);
                    density_squared_error += (reference - replacement).powi(2);
                    filled_gaps += u32::from(reference <= 0.125 && replacement >= 0.5);
                }
            }
        }
        if source_covered == 0 || active == 0 {
            return None;
        }
        Some(ForestCanopyHoldout {
            worst_missing_coverage: f64::from(missing) / f64::from(source_covered),
            worst_added_coverage: f64::from(added) / f64::from(source_covered),
            worst_filled_gap_fraction: f64::from(filled_gaps) / f64::from(active),
            worst_receiver_coverage_rmse: (density_squared_error / f64::from(active)).sqrt(),
        })
    }
}
