use bevy::{
    math::{DVec2, DVec3},
    prelude::*,
};
use mundus_world::{Bounds, GrassPatchIndex, TerrainLayout, TerrainPage};

pub const MAX_LEVEL: u8 = 3;
pub const MAX_PER_TILE: usize = (2 * TerrainLayout::PAGE_CELLS).pow(2) as usize;
pub const VERTICES_PER_CLUMP: usize = 6;
pub const INDICES: [u32; 9] = [0, 1, 3, 1, 2, 4, 2, 0, 5];
pub const BYTES_PER_CLUMP: u64 = VERTICES_PER_CLUMP as u64 * 40 + INDICES.len() as u64 * 4;
pub const RESERVATION: u64 = MAX_PER_TILE as u64 * BYTES_PER_CLUMP;

pub(super) struct Grid {
    origin: [f64; 2],
    bounds: [[f32; 2]; 2],
    step: f64,
    stride: u32,
    first: [u64; 2],
    end: [u64; 2],
    level: u8,
}

impl Grid {
    pub fn new(
        layout: TerrainLayout,
        [min, max]: [[u32; 2]; 2],
        bounds: [[f32; 2]; 2],
        level: u8,
    ) -> Self {
        let spacing = f64::from(layout.spacing);
        let stride = (4.0 / spacing)
            .ceil()
            .clamp(1.0, f64::from(u32::MAX >> MAX_LEVEL)) as u32
            * (1 << level);
        Self {
            origin: layout.origin.map(f64::from),
            bounds,
            step: spacing * f64::from(stride) * 0.5,
            stride,
            first: min.map(|i| (2 * u64::from(i)).div_ceil(u64::from(stride))),
            end: max.map(|i| (2 * u64::from(i)).div_ceil(u64::from(stride))),
            level,
        }
    }

    fn point(&self, cell: [u64; 2]) -> ([f32; 2], u64) {
        // Half-sample coordinates retain the same roots when a parent tile refines.
        let [x, z] = cell.map(|i| i * u64::from(self.stride));
        let seed = x.wrapping_mul(0xD6E8_FEB8_6659_FD93) ^ z;
        let base_step = self.step / f64::from(1 << self.level);
        let point = std::array::from_fn(|axis| {
            let jitter = 0.12 + 0.76 * f64::from(unit(seed, axis as u64));
            (self.origin[axis] + cell[axis] as f64 * self.step + jitter * base_step) as f32
        });
        (point, seed)
    }

    fn candidates(&self, min: DVec2, max: DVec2) -> [std::ops::Range<u64>; 2] {
        std::array::from_fn(|i| {
            let cell = |x: f64| ((x - self.origin[i]) / self.step).floor() as u64;
            let start = cell(min[i]).saturating_sub(1).max(self.first[i]);
            let end = cell(max[i]).saturating_add(2).min(self.end[i]);
            start..end
        })
    }
}

pub(super) struct Clump {
    pub positions: [Vec3; VERTICES_PER_CLUMP],
    pub normals: [Vec3; VERTICES_PER_CLUMP],
    pub colors: [[f32; 4]; VERTICES_PER_CLUMP],
}

pub(super) fn emit(
    page: &TerrainPage,
    grid: Grid,
    patches: &GrassPatchIndex,
    world_bounds: Bounds,
    strength: f32,
    mut visit: impl FnMut(Clump),
) -> usize {
    let mut written = 0;
    let width = grid.end[0] - grid.first[0];
    let mut visited = [false; MAX_PER_TILE];
    let lod_scale = 1.0 + 0.42 * f32::from(grid.level);

    for [ia, ib, ic] in page.indices.as_chunks::<3>().0 {
        let verts = [*ia, *ib, *ic].map(|i| page.vertices[i as usize]);
        let [a, b, c] = verts.map(|v| Vec3::from_array(v.position).as_dvec3());
        let [a_xz, b_xz, c_xz] = [a, b, c].map(|p| DVec2::new(p.x, p.z));
        let u = b_xz - a_xz;
        let v = c_xz - a_xz;
        let det = u.perp_dot(v);
        if det == 0.0 {
            continue;
        }
        let slope = Vec2::new(
            (((b.y - a.y) * v.y - (c.y - a.y) * u.y) / det) as f32,
            (((c.y - a.y) * u.x - (b.y - a.y) * v.x) / det) as f32,
        );
        let [xs, zs] = grid.candidates(a_xz.min(b_xz).min(c_xz), a_xz.max(b_xz).max(c_xz));
        for z in zs {
            for x in xs.clone() {
                let slot = ((z - grid.first[1]) * width + x - grid.first[0]) as usize;
                if visited[slot] {
                    continue;
                }
                let (point, seed) = grid.point([x, z]);
                if !(0..2).all(|i| grid.bounds[0][i] <= point[i] && point[i] < grid.bounds[1][i]) {
                    continue;
                }
                let q = DVec2::from_array(point.map(f64::from)) - a_xz;
                let wb = q.perp_dot(v) / det;
                let wc = u.perp_dot(q) / det;
                let weights = [1.0 - wb - wc, wb, wc];
                if weights.iter().any(|w| *w < -1e-10) {
                    continue;
                }
                visited[slot] = true;
                let material = (0..3)
                    .max_by(|&i, &j| weights[i].total_cmp(&weights[j]))
                    .map(|i| verts[i].material)
                    .unwrap();
                let Some(tuft) = tuft_at(patches, point, material, strength, seed) else {
                    continue;
                };
                let root = DVec3::new(
                    f64::from(point[0]),
                    weights[0] * a.y + wb * b.y + wc * c.y,
                    f64::from(point[1]),
                )
                .as_vec3();
                if let Some(clump) = make_clump(
                    root,
                    slope,
                    tuft,
                    grid.bounds,
                    seed,
                    lod_scale,
                    world_bounds,
                ) {
                    written += 1;
                    visit(clump);
                }
            }
        }
    }
    written
}

struct Tuft {
    color: [f32; 3],
    height: [f32; 2],
    rect: [[f32; 2]; 2],
    width: f32,
}

fn tuft_at(
    patches: &GrassPatchIndex,
    point: [f32; 2],
    material: u16,
    strength: f32,
    seed: u64,
) -> Option<Tuft> {
    let mut best = None;
    let mut density = 0.0;
    let bounds = [point, point.map(f32::next_up)];
    patches.for_each_clip(bounds, |clip| {
        let patch = clip.patch;
        if patch.density > density
            && (patch.terrain_materials.is_empty()
                || patch.terrain_materials.binary_search(&material).is_ok())
        {
            density = patch.density;
            best = Some(Tuft {
                color: patch.color,
                height: patch.blade_height,
                rect: [patch.min, patch.max],
                width: patch.blade_width,
            });
        }
    });
    (unit(seed, 2) < strength * (density / (density + 2.5)))
        .then_some(best)
        .flatten()
}

fn make_clump(
    root: Vec3,
    slope: Vec2,
    tuft: Tuft,
    tile: [[f32; 2]; 2],
    seed: u64,
    lod_scale: f32,
    bounds: Bounds,
) -> Option<Clump> {
    let angle = unit(seed, 3) * std::f32::consts::TAU;
    let directions: [Vec2; 3] =
        std::array::from_fn(|i| Vec2::from_angle(angle + i as f32 * std::f32::consts::TAU / 3.0));
    // Each edge of this small root triangle supports one outward blade. The
    // three tips have separate faces and leave the soil visible between them.
    let width = (4.8 * tuft.width).min(0.20) * lod_scale;
    let roots = directions.map(|d| d * (width / 3.0_f32.sqrt()));
    let [short, tall] = tuft.height;
    let heights: [f32; 3] =
        std::array::from_fn(|i| short + (tall - short) * (0.30 + 0.70 * unit(seed, 4 + i as u64)));
    let tips: [Vec2; 3] = std::array::from_fn(|i| {
        let heading = -directions[(i + 2) % 3];
        let lean = (0.16 + 0.10 * unit(seed, 7 + i as u64)).min(heights[i] * 0.65) * lod_scale;
        let bend = heading.perp() * (unit(seed, 10 + i as u64) - 0.5) * 0.5;
        (roots[i] + roots[(i + 1) % 3]) * 0.5 + (heading + bend) * lean
    });
    let offsets = [roots[0], roots[1], roots[2], tips[0], tips[1], tips[2]];

    // Fit each horizontal axis separately so tufts alongside an authored edge
    // retain their span along that edge and the root centroid stays anchored.
    let center = root.xz();
    let min = Vec2::from_array(tile[0]).max(Vec2::from_array(tuft.rect[0]));
    let max = Vec2::from_array(tile[1].map(f32::next_down))
        .min(Vec2::from_array(tuft.rect[1].map(f32::next_down)));
    let lo = offsets.into_iter().fold(Vec2::ZERO, Vec2::min);
    let hi = offsets.into_iter().fold(Vec2::ZERO, Vec2::max);
    let scale = Vec2::ONE
        .min((center - min) / (-lo).max(Vec2::splat(f32::MIN_POSITIVE)))
        .min((max - center) / hi.max(Vec2::splat(f32::MIN_POSITIVE)));
    let heights = [-0.02, -0.02, -0.02, heights[0], heights[1], heights[2]];
    let positions = std::array::from_fn(|i| {
        let xz = (center + offsets[i] * scale).clamp(min, max);
        Vec3::new(xz.x, root.y + slope.dot(xz - center) + heights[i], xz.y)
    });
    if positions.iter().any(|p| !bounds.contains(p.to_array())) {
        return None;
    }
    let mut normals = [Vec3::ZERO; VERTICES_PER_CLUMP];
    for &[ia, ib, ic] in INDICES.as_chunks::<3>().0 {
        let [a, b, c] = [ia, ib, ic].map(|i| positions[i as usize]);
        let normal = (b - a).cross(c - a).try_normalize()?;
        if normal.y <= 0.0 {
            return None;
        }
        for i in [ia, ib, ic] {
            normals[i as usize] += normal;
        }
    }
    let [r, g, b] = tuft.color;
    let [r, g, b, _] = Color::srgb(r, g, b).to_linear().to_f32_array();
    let colors = std::array::from_fn(|vertex| {
        let shade = [0.62, 0.62, 0.62, 1.05, 0.96, 1.01][vertex];
        [
            (r * shade).min(1.0),
            (g * shade).min(1.0),
            (b * shade).min(1.0),
            0.0,
        ]
    });
    Some(Clump {
        positions,
        normals: normals.map(Vec3::normalize),
        colors,
    })
}

fn unit(seed: u64, lane: u64) -> f32 {
    let mut hash = seed.wrapping_add(0x9E37_79B9_7F4A_7C15_u64.wrapping_mul(lane + 1));
    hash = (hash ^ (hash >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    hash = (hash ^ (hash >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    ((hash ^ (hash >> 31)) >> 40) as f32 / 16_777_216.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_blades_stand_over_the_rendered_slope_with_distinct_grazing_and_aerial_silhouettes() {
        let bounds = Bounds {
            min: [-4.0; 3],
            max: [4.0; 3],
        };
        let rect = [[-4.0; 2], [4.0; 2]];
        let slope = Vec2::new(-0.4, 0.3);
        for seed in 0..128 {
            let tuft = Tuft {
                color: [0.24, 0.5, 0.15],
                height: [0.2, 0.54],
                rect,
                width: 0.035,
            };
            let clump = make_clump(Vec3::ZERO, slope, tuft, rect, seed, 1.0, bounds).unwrap();
            let mut grazing = [0.0_f32; 2];
            for &[a, b, c] in INDICES.as_chunks::<3>().0 {
                let [a, b, c] = [a, b, c].map(|i| clump.positions[i as usize]);
                let area = (b - a).cross(c - a) * 0.5;
                assert!(area.y > 0.012);
                grazing[0] += area.x.abs();
                grazing[1] += area.z.abs();
                assert!(a.xz().distance(b.xz()) <= 0.20);
                assert!(c.xz().length() < 0.33);
            }
            assert!(grazing.into_iter().all(|area| area > 0.025));
            let h = clump.positions.map(|p| p.y - slope.dot(p.xz()));
            assert!(h[..3].iter().all(|h| (h + 0.02).abs() < 1e-5));
            assert!(h[3..].iter().all(|h| (0.2..=0.54).contains(h)));
        }
        assert_eq!(RESERVATION, 282_624);
    }
}
