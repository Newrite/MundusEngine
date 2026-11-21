use bevy::{
    math::{DVec2, DVec3},
    prelude::*,
};
use mundus_world::{Bounds, GrassPatch, GrassPatchIndex, TerrainLayout, TerrainPage};

pub const MAX_LEVEL: u8 = 3;
pub const MAX_PER_TILE: usize = TerrainLayout::PAGE_CELLS.pow(2) as usize;
pub const VERTICES_PER_CLUMP: usize = 8;
pub const INDICES: [u32; 12] = [0, 1, 4, 1, 2, 5, 2, 3, 6, 3, 0, 7];
pub const BYTES_PER_CLUMP: u64 = VERTICES_PER_CLUMP as u64 * 40 + INDICES.len() as u64 * 4;
pub const RESERVATION: u64 = MAX_PER_TILE as u64 * BYTES_PER_CLUMP;

pub(super) struct Grid {
    pub(super) card_cell_coverage: bool,
    origin: [f64; 2],
    bounds: [[f32; 2]; 2],
    step: f64,
    stride: u32,
    first: [u64; 2],
    end: [u64; 2],
    subdivisions: u32,
    level: u8,
}

impl Grid {
    pub fn new(
        layout: TerrainLayout,
        [min, max]: [[u32; 2]; 2],
        bounds: [[f32; 2]; 2],
        level: u8,
        compact: bool,
    ) -> Self {
        let spacing = f64::from(layout.spacing);
        let stride = (4.0 / spacing)
            .ceil()
            .clamp(1.0, f64::from(u32::MAX >> MAX_LEVEL)) as u32
            * (1 << level);
        let subdivisions = if compact { 4 } else { 1 };
        Self {
            card_cell_coverage: false,
            subdivisions,
            origin: layout.origin.map(f64::from),
            bounds,
            step: spacing * f64::from(stride) / f64::from(subdivisions),
            stride,
            first: min.map(|i| {
                let first = u64::from(i) * u64::from(subdivisions);
                if compact {
                    first / u64::from(stride)
                } else {
                    first.div_ceil(u64::from(stride))
                }
            }),
            end: max.map(|i| (u64::from(i) * u64::from(subdivisions)).div_ceil(u64::from(stride))),
            level,
        }
    }

    fn point(&self, mut cell: [u64; 2]) -> ([f32; 2], u64) {
        let mut stride = u64::from(self.stride);
        let mut step = self.step;
        if self.card_cell_coverage {
            // Pick one actual child at every LOD. Neighbours and different tile
            // partitions reach the same level-zero root, seed and density test.
            for level in (1..=self.level).rev() {
                let [x, z] = cell.map(|i| i * stride);
                let quadrant = hash(compact_seed(x, z), 4 + u64::from(level)) >> 62;
                cell = [cell[0] * 2 + (quadrant & 1), cell[1] * 2 + (quadrant >> 1)];
                stride /= 2;
                step *= 0.5;
            }
        }
        let [x, z] = cell.map(|i| i * stride);
        let seed = if self.subdivisions == 1 {
            x << 32 | z
        } else {
            compact_seed(x, z)
        };
        let base_step = self.step / f64::from(1 << self.level);
        let point = std::array::from_fn(|axis| {
            let noise = f64::from(unit(seed, axis as u64));
            let jitter = if self.subdivisions == 1 {
                0.32 + 0.36 * noise
            } else {
                0.08 + 0.84 * noise
            };
            (self.origin[axis] + cell[axis] as f64 * step + jitter * base_step) as f32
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
    grid.visit(page, |root, _, seed, material| {
        if let Some(tint) = patch_sample(
            patches,
            root.xz().to_array(),
            material,
            strength,
            seed,
            |p| p.color,
        ) {
            let point = root.xz().to_array();
            let footprint = (0..2)
                .map(|i| (point[i] - grid.bounds[0][i]).min(grid.bounds[1][i] - point[i]))
                .fold(f32::INFINITY, f32::min);
            let radius = (grid.step as f32 * 0.27)
                .min(1.0 + 0.64 * f32::from(grid.level))
                .min(footprint * 0.97);
            if let Some(clump) = make_clump(root, radius, tint, seed, world_bounds) {
                written += 1;
                visit(clump);
            }
        }
    });
    written
}

impl Grid {
    pub(super) fn rect(&self) -> [[f32; 2]; 2] {
        self.bounds
    }
    pub(super) fn level(&self) -> u8 {
        self.level
    }
    pub(super) fn visit(&self, page: &TerrainPage, mut visit: impl FnMut(Vec3, Vec2, u64, u16)) {
        let grid = self;
        let width = grid.end[0] - grid.first[0];
        let mut visited = vec![false; (width * (grid.end[1] - grid.first[1])) as usize];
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
                    if !(0..2)
                        .all(|i| grid.bounds[0][i] <= point[i] && point[i] < grid.bounds[1][i])
                    {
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
                    let root = DVec3::new(
                        f64::from(point[0]),
                        weights[0] * a.y + wb * b.y + wc * c.y,
                        f64::from(point[1]),
                    )
                    .as_vec3();
                    visit(root, slope, seed, material);
                }
            }
        }
    }
}

pub(super) fn patch_sample<T>(
    patches: &GrassPatchIndex,
    point: [f32; 2],
    material: u16,
    strength: f32,
    seed: u64,
    sample: impl Fn(&GrassPatch) -> T,
) -> Option<T> {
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
            best = Some(sample(patch));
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

fn compact_seed(x: u64, z: u64) -> u64 {
    x.wrapping_mul(0xD6E8_FEB8_6659_FD93) ^ z
}

fn unit(seed: u64, lane: u64) -> f32 {
    (hash(seed, lane) >> 40) as f32 / 16_777_216.0
}

fn hash(seed: u64, lane: u64) -> u64 {
    let mut hash = seed.wrapping_add(0x9E37_79B9_7F4A_7C15_u64.wrapping_mul(lane + 1));
    hash = (hash ^ (hash >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    hash = (hash ^ (hash >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    hash ^ (hash >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coarse_card_cells_select_existing_children_across_all_four_quadrants() {
        for spacing in [2.5, 4.0, 7.0] {
            let layout = TerrainLayout {
                origin: [-317.5, 1.25],
                spacing,
                dimensions: [1025; 2],
            };
            let make = |level, enabled| {
                let mut grid = Grid::new(
                    layout,
                    [[0; 2], [1024; 2]],
                    [[-1000.; 2], [9000.; 2]],
                    level,
                    true,
                );
                grid.card_cell_coverage = enabled;
                grid
            };
            let original = make(0, false);
            let mut child = make(0, true);
            for level in 1..=MAX_LEVEL {
                let parent = make(level, true);
                let mut counts = [0; 4];
                for z in 0..32 {
                    for x in 0..32 {
                        let target = parent.point([x, z]);
                        let mut matches = 0;
                        for quadrant in 0..4u64 {
                            let cell = [2 * x + (quadrant & 1), 2 * z + (quadrant >> 1)];
                            let candidate = child.point(cell);
                            if level == 1 {
                                assert_eq!(candidate, original.point(cell));
                            }
                            if candidate == target {
                                counts[quadrant as usize] += 1;
                                matches += 1;
                            }
                        }
                        assert_eq!(matches, 1);
                    }
                }
                assert!(counts.iter().all(|n| (180..330).contains(n)), "{counts:?}");
                child = parent;
            }
        }
    }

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
