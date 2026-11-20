use bevy::{
    math::{DVec2, DVec3},
    prelude::*,
};
use mundus_world::{Bounds, GrassPatchIndex, TerrainLayout, TerrainPage};

pub const MAX_LEVEL: u8 = 3;
pub const MAX_PER_TILE: usize = TerrainLayout::PAGE_CELLS.pow(2) as usize;
pub const VERTICES_PER_CLUMP: usize = 8;
pub const INDICES: [u32; 12] = [0, 1, 4, 1, 2, 5, 2, 3, 6, 3, 0, 7];
pub const BYTES_PER_CLUMP: u64 = VERTICES_PER_CLUMP as u64 * 40 + INDICES.len() as u64 * 4;
pub const RESERVATION: u64 = MAX_PER_TILE as u64 * BYTES_PER_CLUMP;

pub(super) struct Grid {
    origin: [f64; 2],
    bounds: [[f32; 2]; 2],
    step: f64,
    stride: u32,
    first: [u32; 2],
    end: [u32; 2],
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
            step: spacing * f64::from(stride),
            stride,
            first: min.map(|i| i.div_ceil(stride)),
            end: max.map(|i| i.div_ceil(stride)),
            level,
        }
    }

    fn point(&self, cell: [u32; 2]) -> ([f32; 2], u64) {
        let [x, z] = cell.map(|i| i * self.stride);
        let seed = (u64::from(x) << 32) | u64::from(z);
        let base_step = self.step / f64::from(1 << self.level);
        let point = std::array::from_fn(|axis| {
            let jitter = 0.32 + 0.36 * f64::from(unit(seed, axis as u64));
            (self.origin[axis] + f64::from(cell[axis]) * self.step + jitter * base_step) as f32
        });
        (point, seed)
    }

    fn candidates(&self, min: DVec2, max: DVec2) -> [std::ops::Range<u32>; 2] {
        std::array::from_fn(|i| {
            let cell = |x: f64| ((x - self.origin[i]) / self.step).floor() as u32;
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
                let Some(tint) = patch_tint(patches, point, material, strength, seed) else {
                    continue;
                };
                let root = DVec3::new(
                    f64::from(point[0]),
                    weights[0] * a.y + wb * b.y + wc * c.y,
                    f64::from(point[1]),
                )
                .as_vec3();
                let footprint = (0..2)
                    .map(|i| (point[i] - grid.bounds[0][i]).min(grid.bounds[1][i] - point[i]))
                    .fold(f32::INFINITY, f32::min);
                let radius = (grid.step as f32 * 0.27)
                    .min(1.00 + 0.64 * f32::from(grid.level))
                    .min(footprint * 0.97);
                if let Some(clump) = make_clump(root, radius, tint, seed, world_bounds) {
                    written += 1;
                    visit(clump);
                }
            }
        }
    }
    written
}

fn patch_tint(
    patches: &GrassPatchIndex,
    point: [f32; 2],
    material: u16,
    strength: f32,
    seed: u64,
) -> Option<[f32; 3]> {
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
            best = Some(patch.color);
        }
    });
    (unit(seed, 2) < strength * (density / (density + 2.5)))
        .then_some(best)
        .flatten()
}

fn make_clump(
    root: Vec3,
    radius: f32,
    [r, g, b]: [f32; 3],
    seed: u64,
    bounds: Bounds,
) -> Option<Clump> {
    let angle = unit(seed, 3) * std::f32::consts::TAU;
    let base_y = root.y - radius * 0.09;
    let outward = |angle: f32| {
        let (sin, cos) = angle.sin_cos();
        Vec3::new(cos, 0.0, sin)
    };
    let positions = std::array::from_fn(|vertex| {
        let leaf = vertex % 4;
        let heading = angle + leaf as f32 * std::f32::consts::FRAC_PI_2;
        if vertex < 4 {
            Vec3::new(root.x, base_y, root.z) + outward(heading) * (radius * 0.26)
        } else {
            let lane = 3 * leaf as u64 + 4;
            let bend = heading + std::f32::consts::FRAC_PI_4 + (unit(seed, lane) - 0.5) * 0.8;
            let reach = radius * (0.48 + 0.52 * unit(seed, lane + 1));
            let height = radius.min(1.2) * (0.43 + 0.24 * unit(seed, lane + 2));
            root + outward(bend) * reach + Vec3::Y * height
        }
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
    let [r, g, b, _] = Color::srgb(r, g, b).to_linear().to_f32_array();
    let colors = std::array::from_fn(|vertex| {
        let shade = if vertex < 4 { 0.66 } else { 1.06 };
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
    fn middle_clump_preserves_top_facing_leaf_area_in_its_storage_budget() {
        let bounds = Bounds {
            min: [-4.0; 3],
            max: [4.0; 3],
        };
        let clump = make_clump(Vec3::ZERO, 1.0, [0.24, 0.5, 0.15], 0, bounds).unwrap();
        let area: f32 = INDICES
            .as_chunks::<3>()
            .0
            .iter()
            .map(|&[a, b, c]| {
                let [a, b, c] = [a, b, c].map(|i| clump.positions[i as usize]);
                (b - a).cross(c - a).y * 0.5
            })
            .sum();
        assert!(area >= 0.25);
        assert_eq!(RESERVATION, 94_208);
    }
}
