use super::compact;
use bevy::math::DVec2;
use mundus_world::{GrassPatchIndex, TerrainPage};

const BINS: usize = 16;

/// Local integral of the actual accepted cards' opaque face areas. Fixed size
/// regardless of world extent; filtering clips to this draw's physical bounds.
pub(super) struct CardArea {
    min: DVec2,
    extent: DVec2,
    integral: [[f64; BINS + 1]; BINS + 1],
}

impl CardArea {
    pub fn new(page: &TerrainPage, compact: Option<&compact::Page>) -> Self {
        let mut min = DVec2::splat(f64::INFINITY);
        let mut max = DVec2::splat(f64::NEG_INFINITY);
        for v in &page.vertices {
            let xz = DVec2::new(f64::from(v.position[0]), f64::from(v.position[2]));
            min = min.min(xz);
            max = max.max(xz);
        }
        let mut result = Self {
            min,
            extent: max - min,
            integral: [[0.; BINS + 1]; BINS + 1],
        };
        if let Some(cards) = compact {
            for (xz, area) in cards.card_areas() {
                let cell = result.grid(xz.as_dvec2());
                result.integral[(cell.y as usize).min(BINS - 1) + 1]
                    [(cell.x as usize).min(BINS - 1) + 1] += area;
            }
            for z in 1..=BINS {
                let mut row = 0.;
                for x in 1..=BINS {
                    row += result.integral[z][x];
                    result.integral[z][x] = row + result.integral[z - 1][x];
                }
            }
        }
        result
    }

    fn grid(&self, xz: DVec2) -> DVec2 {
        ((xz - self.min) / self.extent * BINS as f64).clamp(DVec2::ZERO, DVec2::splat(BINS as f64))
    }

    fn sample(&self, grid: DVec2) -> f64 {
        let x = (grid.x as usize).min(BINS - 1);
        let z = (grid.y as usize).min(BINS - 1);
        let tx = grid.x - x as f64;
        let tz = grid.y - z as f64;
        let f = &self.integral;
        let row = |i: usize| f[i][x] + tx * (f[i][x + 1] - f[i][x]);
        row(z) + tz * (row(z + 1) - row(z))
    }

    fn at(&self, xz: DVec2) -> f32 {
        if self.integral[BINS][BINS] == 0. {
            return 0.;
        }
        let lo = self.grid(xz - DVec2::splat(16.));
        let hi = self.grid(xz + DVec2::splat(16.));
        let area = self.sample(hi) + self.sample(lo)
            - self.sample(DVec2::new(lo.x, hi.y))
            - self.sample(DVec2::new(hi.x, lo.y));
        let meters = (hi - lo) * self.extent / BINS as f64;
        (area / (meters.x * meters.y)).clamp(0., f64::from(f32::MAX)) as f32
    }
}

pub(super) fn finish(
    page: &TerrainPage,
    patches: &GrassPatchIndex,
    cards: &CardArea,
    moments: &mut [[f32; 2]],
) {
    for (v, uv) in page.vertices.iter().zip(moments.iter_mut()) {
        if uv[0] > 0. {
            uv[1] = cards.at(DVec2::new(
                f64::from(v.position[0]),
                f64::from(v.position[2]),
            ));
        }
    }
    for indices in page.indices.chunks_exact(3) {
        if indices.iter().all(|&i| moments[i as usize][0] == 0.) {
            continue;
        }
        let vertices = [indices[0], indices[1], indices[2]].map(|i| page.vertices[i as usize]);
        let [a, b, c] = vertices.map(|v| v.material);
        let mut valid = a == b && b == c;
        if valid {
            let xs = vertices.map(|v| v.position[0]);
            let zs = vertices.map(|v| v.position[2]);
            let rect = [
                [
                    xs.into_iter().fold(f32::INFINITY, f32::min),
                    zs.into_iter().fold(f32::INFINITY, f32::min),
                ],
                [
                    xs.into_iter().fold(f32::NEG_INFINITY, f32::max),
                    zs.into_iter().fold(f32::NEG_INFINITY, f32::max),
                ],
            ];
            let mut covered = false;
            let closed = [rect[0].map(f32::next_down), rect[1].map(f32::next_up)];
            patches.for_each_clip(closed, |clip| {
                let p = clip.patch;
                if p.density > 0.
                    && (p.terrain_materials.is_empty()
                        || p.terrain_materials.binary_search(&a).is_ok())
                {
                    covered = true;
                    valid &= (0..2).all(|i| p.min[i] <= rect[0][i] && p.max[i] >= rect[1][i]);
                }
            });
            valid &= covered;
        }
        // No interpolation of a new response across an unresolved patch edge or
        // a mixed displayed material. Shared vertices only erode the safe side.
        if !valid {
            for &i in indices {
                moments[i as usize] = [0.; 2];
            }
        }
    }
}
