use glam::{DVec2, DVec3, Vec3};
use mundus_world::MeshGeometry;

use super::{FoliageTexture, interpolate_uv, positions, triangles, uvs};

pub(super) const PIXELS: usize = 48;
pub(super) const VIEWS: usize = 12;
pub(super) const SHADOW_VIEWS: usize = 32;

#[derive(Clone, Copy)]
pub(super) struct Mask<'a> {
    pub texture: &'a FoliageTexture<'a>,
    pub cutoff: f64,
}

#[derive(Default)]
pub(super) struct Metrics {
    pub mean_iou: f64,
    pub worst_iou: f64,
    pub candidate_area: f64,
    pub reference_area: f64,
    pub candidate_pixels: u64,
    pub reference_pixels: u64,
}

pub(super) fn compare(
    reference: &MeshGeometry,
    candidate: &MeshGeometry,
    mask: Mask<'_>,
    candidate_masked: bool,
) -> Metrics {
    let projection = Projection::new(reference);
    projection
        .measure(reference, Some(mask))
        .compare(&projection.measure(candidate, candidate_masked.then_some(mask)))
}

pub(super) struct Projection<const N: usize = VIEWS>([View; N]);

struct View {
    right: DVec3,
    up: DVec3,
    origin: DVec2,
    scale: f64,
}

impl Projection<VIEWS> {
    pub(super) fn new(reference: &MeshGeometry) -> Self {
        Self::from_angles(reference, |i| {
            // Horizontally distributed yaw plus high and low oblique views.
            let yaw = (i % 6) as f64 * std::f64::consts::TAU / 6.0;
            let pitch: f64 = if i < 6 {
                0.0
            } else if i % 2 == 0 {
                0.55
            } else {
                -0.42
            };
            (yaw, pitch)
        })
    }
}

impl Projection<SHADOW_VIEWS> {
    pub(super) fn directional(reference: &MeshGeometry) -> Self {
        // Include grazing light and steep sun. Stagger adjacent elevation rings.
        Self::from_angles(reference, |view| {
            let ring = view / 8;
            let yaw = (view % 8) as f64 + (ring % 2) as f64 * 0.5;
            let elevation: [f64; 4] = [5., 20., 45., 75.];
            (
                yaw * std::f64::consts::TAU / 8.,
                elevation[ring].to_radians(),
            )
        })
    }
}

impl<const N: usize> Projection<N> {
    fn from_angles(reference: &MeshGeometry, angles: impl Fn(usize) -> (f64, f64)) -> Self {
        Self(std::array::from_fn(|i| {
            let (yaw, pitch) = angles(i);
            let right = DVec3::new(yaw.cos(), 0.0, yaw.sin());
            let up = DVec3::new(
                yaw.sin() * pitch.sin(),
                pitch.cos(),
                -yaw.cos() * pitch.sin(),
            );
            let mut min = DVec2::splat(f64::INFINITY);
            let mut max = DVec2::splat(f64::NEG_INFINITY);
            for v in &reference.vertices {
                let p = Vec3::from_array(v.position).as_dvec3();
                let p = DVec2::new(right.dot(p), up.dot(p));
                min = min.min(p);
                max = max.max(p);
            }
            let extent = (max - min).max_element();
            let scale = if extent > 0.0 {
                (PIXELS - 4) as f64 / extent
            } else {
                1.0
            };
            View {
                right,
                up,
                origin: min.midpoint(max),
                scale,
            }
        }))
    }

    pub(super) fn measure(&self, mesh: &MeshGeometry, mask: Option<Mask<'_>>) -> Footprints<N> {
        Footprints(std::array::from_fn(|view| {
            let view = &self.0[view];
            let mut map = Footprint {
                rows: [0; PIXELS],
                area: 0.0,
            };
            for v in triangles(mesh) {
                let p = positions(v).map(|p| {
                    let p = DVec2::new(view.right.dot(p), view.up.dot(p));
                    (p - view.origin) * view.scale + DVec2::splat(PIXELS as f64 * 0.5)
                });
                map.raster(p, uvs(v), mask);
            }
            map
        }))
    }

    pub(super) fn silhouette_error_m(
        &self,
        reference: &Footprints<N>,
        candidate: &Footprints<N>,
    ) -> f32 {
        let error = self
            .0
            .iter()
            .zip(reference.0.iter().zip(&candidate.0))
            .map(|(view, (reference, candidate))| {
                let pixels = reference
                    .separation_squared(candidate)
                    .max(candidate.separation_squared(reference));
                (f64::from(pixels).sqrt() + std::f64::consts::SQRT_2) / view.scale
            })
            .fold(0.0, f64::max);
        (error.min(f64::from(f32::MAX)) as f32)
            .next_up()
            .min(f32::MAX)
    }
}

pub(super) struct Footprints<const N: usize = VIEWS>([Footprint; N]);

impl<const N: usize> Footprints<N> {
    pub(super) fn compare(&self, candidate: &Self) -> Metrics {
        let mut metrics = Metrics {
            worst_iou: 1.0,
            ..Metrics::default()
        };
        for (reference, candidate) in self.0.iter().zip(&candidate.0) {
            let mut intersection = 0;
            let mut union = 0;
            for (&ref_row, &candidate_row) in reference.rows.iter().zip(&candidate.rows) {
                intersection += (ref_row & candidate_row).count_ones();
                union += (ref_row | candidate_row).count_ones();
                metrics.reference_pixels += u64::from(ref_row.count_ones());
                metrics.candidate_pixels += u64::from(candidate_row.count_ones());
            }
            let iou = if union == 0 {
                1.0
            } else {
                f64::from(intersection) / f64::from(union)
            };
            metrics.mean_iou += iou / N as f64;
            metrics.worst_iou = metrics.worst_iou.min(iou);
            metrics.reference_area += reference.area;
            metrics.candidate_area += candidate.area;
        }
        metrics
    }
}

struct Footprint {
    rows: [u64; PIXELS],
    // Sum of unclipped triangle footprints, including overlap. This is a
    // submitted raster-work estimate and independent of visible coverage.
    area: f64,
}

impl Footprint {
    fn separation_squared(&self, other: &Self) -> u32 {
        let mut farthest = 0;
        for (y, (&source, &destination)) in self.rows.iter().zip(&other.rows).enumerate() {
            let mut uncovered = source & !destination;
            while uncovered != 0 {
                let x = uncovered.trailing_zeros();
                uncovered &= uncovered - 1;
                let mut nearest = (2 * PIXELS.pow(2)) as u32;
                for (other_y, row) in other.rows.iter().copied().enumerate() {
                    let dy = y.abs_diff(other_y) as u32;
                    if row == 0 || dy * dy >= nearest {
                        continue;
                    }
                    let left = row & ((1 << (x + 1)) - 1);
                    let right = row >> x;
                    let dx_left = if left == 0 {
                        u64::BITS
                    } else {
                        x + 1 + left.leading_zeros() - u64::BITS
                    };
                    let dx = dx_left.min(right.trailing_zeros());
                    nearest = nearest.min(dx * dx + dy * dy);
                }
                farthest = farthest.max(nearest);
            }
        }
        farthest
    }

    fn raster(&mut self, p: [DVec2; 3], uv: [DVec2; 3], mask: Option<Mask<'_>>) {
        let edge = |a: DVec2, b: DVec2, q: DVec2| (b - a).perp_dot(q - a);
        let signed_area = edge(p[0], p[1], p[2]);
        // The stock rigid material culls back faces. Authored two-sided cards
        // provide both windings, while the closed proxy has an exterior winding.
        if signed_area <= 1e-12 {
            return;
        }
        self.area += 0.5 * signed_area;
        let low = p[0].min(p[1]).min(p[2]).floor().max(DVec2::ZERO);
        let high = p[0]
            .max(p[1])
            .max(p[2])
            .ceil()
            .min(DVec2::splat(PIXELS as f64));
        for y in low.y as usize..high.y as usize {
            for x in low.x as usize..high.x as usize {
                let bit = 1 << x;
                if self.rows[y] & bit != 0 {
                    continue;
                }
                let q = DVec2::new(x as f64 + 0.5, y as f64 + 0.5);
                let weights = DVec3::new(
                    edge(p[1], p[2], q) / signed_area,
                    edge(p[2], p[0], q) / signed_area,
                    edge(p[0], p[1], q) / signed_area,
                );
                if weights.min_element() >= -1e-10
                    && mask.is_none_or(|mask| {
                        mask.texture
                            .visible(interpolate_uv(uv, weights), mask.cutoff)
                    })
                {
                    self.rows[y] |= bit;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silhouette_distance_searches_both_sides_of_a_pixel() {
        let mut source = Footprint {
            rows: [0; PIXELS],
            area: 0.0,
        };
        source.rows[5] = 1 << 5;
        let mut destination = Footprint {
            rows: [0; PIXELS],
            area: 0.0,
        };
        destination.rows[1] = 1 << 2;
        assert_eq!(source.separation_squared(&destination), 25);
        assert_eq!(destination.separation_squared(&source), 25);
        destination.rows[5] = 1 << 11;
        assert_eq!(source.separation_squared(&destination), 25);
        destination.rows[5] |= 1 << 5;
        assert_eq!(source.separation_squared(&destination), 0);
        assert_eq!(destination.separation_squared(&source), 36);
    }
}
