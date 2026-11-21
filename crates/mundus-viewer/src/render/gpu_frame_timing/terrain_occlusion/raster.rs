//! A certificate covers a continuous screen rectangle. Every cell used by a group
//! has one front-facing opaque triangle containing all four corners with a pixel
//! guard. Reverse-Z is bounded using the farthest triangle vertex; holes stay open.
use bevy::math::{DMat4, DVec2, DVec3, Mat4, UVec2, Vec3};
const CELL: u32 = 8;
const PIXEL_GUARD: f64 = 1.0;
const DEPTH_GUARD: f64 = 2.0e-7;

#[derive(Clone, Copy, Debug)]
pub(super) struct Rect {
    pub(super) low: DVec2,
    pub(super) high: DVec2,
}

impl Rect {
    fn corners(self) -> [DVec2; 4] {
        [
            self.low,
            DVec2::new(self.low.x, self.high.y),
            self.high,
            DVec2::new(self.high.x, self.low.y),
        ]
    }
}

#[derive(Clone, Copy)]
struct Triangle {
    points: [DVec3; 3],
    far: f64,
    bounds: Rect,
}

impl Triangle {
    fn new(points: [DVec3; 3]) -> Option<Self> {
        let [a, b, c] = points.map(|p| p.truncate());
        // WebGPU front face Ccw in normalized device coordinates (our Y axis is up).
        if (b - a).perp_dot(c - a) <= 1.0e-7 {
            return None;
        }
        Some(Self {
            far: points.iter().map(|p| p.z).fold(f64::INFINITY, f64::min),
            bounds: Rect {
                low: a.min(b).min(c),
                high: a.max(b).max(c),
            },
            points,
        })
    }
    fn covers(&self, rect: Rect) -> bool {
        let corners = rect.corners();
        (0..3).all(|i| {
            let a = self.points[i].truncate();
            let edge = self.points[(i + 1) % 3].truncate() - a;
            let guard = PIXEL_GUARD * edge.length();
            corners.iter().all(|p| edge.perp_dot(*p - a) > guard)
        })
    }
    // Independent check using barycentric coordinates and interpolated device depth
    // at each corner. Both interpolants and each triangle half-space are affine.
    fn oracle(&self, rect: Rect, near: f64) -> bool {
        let [a, b, c] = self.points;
        let u = (b - a).truncate();
        let v = (c - a).truncate();
        let det = u.x * v.y - u.y * v.x;
        rect.corners().into_iter().all(|p| {
            let d = p - a.truncate();
            let s = (d.x * v.y - d.y * v.x) / det;
            let t = (u.x * d.y - u.y * d.x) / det;
            s >= 0.
                && t >= 0.
                && s + t <= 1.
                && a.z + s * (b.z - a.z) + t * (c.z - a.z) > near + DEPTH_GUARD
        })
    }
}

#[derive(Clone, Copy)]
pub(super) struct Projection {
    pub matrix: Mat4,
    pub size: UVec2,
}

/// Interval enclosure of an entire group in homogeneous clip space. Moving
/// the matrix's absolute value out of the draw loop avoids eight repeated
/// projections. Independent numerator/denominator extrema enlarge the bound.
pub(super) struct BoundsProjection {
    matrix: DMat4,
    absolute: DMat4,
    pixels: DVec2,
}
impl BoundsProjection {
    pub fn new(projection: Projection) -> Self {
        let matrix = projection.matrix.as_dmat4();
        Self {
            matrix,
            absolute: DMat4::from_cols(
                matrix.x_axis.abs(),
                matrix.y_axis.abs(),
                matrix.z_axis.abs(),
                matrix.w_axis.abs(),
            ),
            pixels: projection.size.as_dvec2(),
        }
    }
    pub fn bounds(&self, [low, high]: [Vec3; 2]) -> Option<(Rect, f64)> {
        let lo = low.as_dvec3();
        let hi = high.as_dvec3();
        let center = (lo + hi) * 0.5;
        let radius = (hi - lo) * 0.5;
        let clip = self.matrix * center.extend(1.);
        let extent = self.absolute * radius.extend(0.);
        // Enclose GPU f32 matrix products, sums and division, including
        // cancellation on a translated camera. Input endpoints are exact f32s.
        let error =
            (self.absolute * lo.abs().max(hi.abs()).extend(1.)) * (32. * f64::from(f32::EPSILON));
        let min = clip - extent - error;
        let max = clip + extent + error;
        if !min.is_finite() || !max.is_finite() || min.w <= 0. || min.z <= 0. || max.z >= min.w {
            return None;
        }
        let low = (min.truncate().truncate() / min.w).min(min.truncate().truncate() / max.w);
        let high = (max.truncate().truncate() / min.w).max(max.truncate().truncate() / max.w);
        let low = (low + 1.) * (self.pixels * 0.5) - PIXEL_GUARD;
        let high = (high + 1.) * (self.pixels * 0.5) + PIXEL_GUARD;
        (low.cmpge(DVec2::ZERO).all() && high.cmplt(self.pixels).all())
            .then_some((Rect { low, high }, max.z / min.w))
    }
}

impl Projection {
    pub fn point(&self, world: Vec3) -> Option<DVec3> {
        let p = world.extend(1.);
        let clip = self.matrix * p;
        // Bound error from the f32 dot products, including cancellation on translated
        // cameras. Reject numerically ill-conditioned points rather than trusting a
        // fixed pixel bias at the near plane. Allow no clipping in the depth axis.
        let abs_sum = self.matrix.x_axis.abs() * p.x.abs()
            + self.matrix.y_axis.abs() * p.y.abs()
            + self.matrix.z_axis.abs() * p.z.abs()
            + self.matrix.w_axis.abs();
        let err = abs_sum * (16. * f32::EPSILON);
        if !clip.is_finite()
            || !err.is_finite()
            || clip.w <= err.w
            || clip.z <= err.z
            || clip.z + err.z >= clip.w - err.w
        {
            return None;
        }
        let ndc = clip.truncate() / clip.w;
        let uncertainty = (err.truncate() + ndc.abs() * err.w) / (clip.w - err.w);
        if (uncertainty.truncate() * self.size.as_vec2()).max_element() > 0.25
            || f64::from(uncertainty.z) > DEPTH_GUARD * 0.25
        {
            return None;
        }
        Some(
            ((ndc.truncate().as_dvec2() + 1.) * self.size.as_dvec2() * 0.5)
                .extend(f64::from(ndc.z)),
        )
    }

    pub fn bounds(&self, corners: [Vec3; 8]) -> Option<(Rect, f64)> {
        let mut low = DVec2::splat(f64::INFINITY);
        let mut high = DVec2::splat(f64::NEG_INFINITY);
        let mut near: f64 = 0.;
        for pos in corners {
            let p = self.point(pos)?;
            low = low.min(p.truncate());
            high = high.max(p.truncate());
            near = near.max(p.z);
        }
        // Partial/off-screen, clipped and invalid groups stay visible. Expand for
        // raster sample positions and numerical uncertainty on the candidate itself.
        low -= PIXEL_GUARD;
        high += PIXEL_GUARD;
        (low.cmpge(DVec2::ZERO).all() && high.cmplt(self.size.as_dvec2()).all())
            .then_some((Rect { low, high }, near))
    }
}

#[derive(Default)]
struct Cell {
    covering: Option<usize>,
    intersecting: Vec<usize>,
}

pub(super) struct Raster {
    pub projection: Projection,
    triangles: Vec<Triangle>,
    cells: Vec<Cell>,
    size: UVec2,
    pub cell_pixels: u32,
    remaining_entries: usize,
    pub budget_skipped: usize,
}

#[derive(Default, Debug)]
pub(super) struct Proof {
    pub whole: bool,
    pub tiled: bool,
    pub oracle_failed: bool,
}

impl Raster {
    pub fn new(projection: Projection) -> Self {
        let cell_pixels = CELL.max(projection.size.max_element().div_ceil(512));
        let size = UVec2::new(
            projection.size.x.div_ceil(cell_pixels),
            projection.size.y.div_ceil(cell_pixels),
        );
        Self {
            projection,
            triangles: Vec::new(),
            cells: (0..size.x as usize * size.y as usize)
                .map(|_| Cell::default())
                .collect(),
            size,
            cell_pixels,
            remaining_entries: size.x as usize * size.y as usize * 32,
            budget_skipped: 0,
        }
    }

    fn cell(&self, p: DVec2) -> UVec2 {
        (p / f64::from(self.cell_pixels))
            .as_uvec2()
            .min(self.size - UVec2::ONE)
    }
    fn rect(&self, x: u32, y: u32) -> Rect {
        let low = UVec2::new(x, y) * self.cell_pixels;
        Rect {
            low: low.as_dvec2(),
            high: (low + self.cell_pixels)
                .min(self.projection.size)
                .as_dvec2(),
        }
    }
    fn slot(&self, x: u32, y: u32) -> usize {
        y as usize * self.size.x as usize + x as usize
    }

    pub fn insert(&mut self, points: [Vec3; 3]) {
        let [Some(a), Some(b), Some(c)] = points.map(|p| self.projection.point(p)) else {
            return;
        };
        self.insert_screen([a, b, c]);
    }

    fn insert_screen(&mut self, points: [DVec3; 3]) {
        let Some(tri) = Triangle::new(points) else {
            return;
        };
        if tri.bounds.high.cmplt(DVec2::ZERO).any()
            || tri.bounds.low.cmpge(self.projection.size.as_dvec2()).any()
        {
            return;
        }
        let lo = self.cell(tri.bounds.low.max(DVec2::ZERO));
        let hi = self.cell(tri.bounds.high.max(DVec2::ZERO));
        let index = self.triangles.len();
        let entries = (hi.x - lo.x + 1) as usize * (hi.y - lo.y + 1) as usize;
        if entries > self.remaining_entries {
            self.budget_skipped += 1;
            return;
        }
        self.remaining_entries -= entries;
        for y in lo.y..=hi.y {
            for x in lo.x..=hi.x {
                let rect = self.rect(x, y);
                let slot = self.slot(x, y);
                let cell = &mut self.cells[slot];
                cell.intersecting.push(index);
                if cell
                    .covering
                    .is_none_or(|i| self.triangles[i].far < tri.far)
                    && tri.covers(rect)
                {
                    cell.covering = Some(index);
                }
            }
        }
        self.triangles.push(tri);
    }

    pub fn query(&self, rect: Rect, near: f64) -> Proof {
        let middle = self.cell((rect.low + rect.high) * 0.5);
        let mut proof = Proof::default();
        for &i in &self.cells[self.slot(middle.x, middle.y)].intersecting {
            let tri = &self.triangles[i];
            if tri.far > near + DEPTH_GUARD && tri.covers(rect) {
                proof.oracle_failed = !tri.oracle(rect, near);
                proof.whole = !proof.oracle_failed;
                break;
            }
        }
        let lo = self.cell(rect.low);
        let hi = self.cell(rect.high);
        for y in lo.y..=hi.y {
            for x in lo.x..=hi.x {
                let Some(i) = self.cells[self.slot(x, y)].covering else {
                    return proof;
                };
                let tri = &self.triangles[i];
                if tri.far <= near + DEPTH_GUARD {
                    return proof;
                }
                if !tri.oracle(self.rect(x, y), near) {
                    proof.oracle_failed = true;
                    return proof;
                }
            }
        }
        proof.tiled = true;
        proof
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn grid() -> Raster {
        Raster::new(Projection {
            matrix: Mat4::IDENTITY,
            size: UVec2::splat(64),
        })
    }
    fn rect(x: f64, right: f64) -> Rect {
        Rect {
            low: DVec2::new(x, 17.),
            high: DVec2::new(right, 22.),
        }
    }
    fn point(x: f64, y: f64, z: f64) -> DVec3 {
        DVec3::new(x, y, z)
    }
    fn cover(g: &mut Raster, x: f64, depth: f64) {
        g.insert_screen([
            point(x - 8., 8., depth),
            point(x + 19., 8., depth),
            point(x + 5.5, 40., depth),
        ]);
    }
    #[test]
    fn interval_projection_encloses_translated_camera_corners_and_rejects_clipping() {
        use bevy::{
            camera::{CameraProjection, PerspectiveProjection},
            prelude::Transform,
        };
        let camera = Transform::from_xyz(10., 1., 33.).looking_at(Vec3::new(2., 0., -20.), Vec3::Y);
        let perspective = PerspectiveProjection {
            fov: 1.,
            aspect_ratio: 1.5,
            near: 0.1,
            ..Default::default()
        };
        let proj = Projection {
            matrix: perspective.get_clip_from_view() * camera.to_matrix().inverse(),
            size: UVec2::new(3440, 1440),
        };
        let intervals = BoundsProjection::new(proj);
        for x in [-4., 2., 8.] {
            let low = Vec3::new(x, -2., -20.);
            let high = low + Vec3::new(5., 4., 3.);
            let corners = std::array::from_fn(|i| {
                Vec3::new(
                    if i & 1 == 0 { low.x } else { high.x },
                    if i & 2 == 0 { low.y } else { high.y },
                    if i & 4 == 0 { low.z } else { high.z },
                )
            });
            let (exact, z) = proj.bounds(corners).unwrap();
            let (bound, near) = intervals.bounds([low, high]).unwrap();
            assert!(
                bound.low.cmple(exact.low).all() && bound.high.cmpge(exact.high).all() && near >= z
            );
        }
        assert!(
            intervals
                .bounds([Vec3::new(9., 0., 32.), Vec3::new(11., 2., 34.)])
                .is_none()
        );
    }
    #[test]
    fn separate_terrain_triangles_cover_a_group_only_if_every_cell_has_one_witness() {
        let mut g = grid();
        cover(&mut g, 16., 0.8);
        cover(&mut g, 24., 0.82);
        let covered = g.query(rect(17., 30.), 0.6);
        assert!(covered.tiled && !covered.whole && !covered.oracle_failed);
        assert!(!g.query(rect(17., 38.), 0.6).tiled);
        assert!(!g.query(rect(17., 30.), 0.8).tiled);
        let cleared = grid();
        assert!(!cleared.query(rect(17., 30.), 0.6).tiled);
        let mut aperture = grid();
        cover(&mut aperture, 16., 0.8);
        cover(&mut aperture, 32., 0.8);
        let gap = aperture.query(rect(17., 38.), 0.6);
        assert!(!gap.whole && !gap.tiled && !gap.oracle_failed);
    }
    #[test]
    fn projection_keeps_near_plane_and_numerical_ambiguity_visible() {
        let g = grid();
        assert!(g.projection.point(Vec3::new(0., 0., -0.1)).is_none());
        assert!(g.projection.point(Vec3::new(0., 0., 1.)).is_none());
        assert!(g.projection.point(Vec3::new(0., 0., f32::NAN)).is_none());
        assert!(g.projection.bounds([Vec3::new(1., 0., 0.001); 8]).is_none());
    }
}
