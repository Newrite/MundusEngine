//! Generate deterministic World exterior data for renderer and streaming measurements.
//! Use the same options with `--placements 5000` and `--placements 200000` for a placement-count comparison.

use std::env;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Write};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use glam::{Mat3, Quat, Vec3};
use mundus_records::RecordKey;
use mundus_vfs::{Mount, Vfs};
use mundus_world::{
    BaseAlpha, Bounds, GrassPatch, MeshAsset, Placement, Pose, Primitive, RecordBase, Space,
    SpawnPoint, Sun, Terrain, TerrainLayout, TerrainSample, TextureAsset, TextureLayout,
    WORLD_FORMAT_VERSION, WORLD_INDEX_KEY, WaterSurface, WorldError, WorldIndex,
    WorldRepresentation,
    records_native::authoring::{
        AuthoredGeometry, AuthoredMaterial, NativeAuthoring, open_generated_catalog,
    },
};
use serde::ser::SerializeSeq;
use serde::{Serialize, Serializer};

const WORLD: &str = "exterior-stress";
const PACKAGE: &str = "mundus.generated.exterior-stress";
const SCENE_KEY: &str = "world/exterior-stress/scene.json";
const PORTAL_LAB: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/portal-lab");
const ALPHA_LAB: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/alpha-lab");
const MESHES: [&str; 2] = ["obelisk", "sculpture"];
const SKINNED_PROP: &str = "skinned-prop";
const LATTICE_TEXTURE: &str = "jade-lattice";
const LATTICE_TEXTURE_SIZE: u32 = 128;
const ALPHA_BLOCK_SIZE: u32 = 16;
const BLEND_BLOCK_INTERVAL: u32 = 8;
const PANEL_SIZE: [f32; 3] = [3.6, 5.0, 0.075];
const DENSE_CENTERS: [f32; 6] = [0.10, 0.26, 0.42, 0.58, 0.74, 0.90];
const DENSE_HALF_WIDTH: f32 = 0.032;
const LANDMARK_SIZE: [f32; 3] = [8.0, 14.0, 8.0];
const PROP_MARGIN: f32 = 7.0;
const Y_BOUNDS: [f32; 2] = [-96.0, 96.0];
const WATER_Y: f32 = -6.0;
const PATTERN_SIZE: u32 = 8;

const USAGE: &str = "\
streaming_stress_corpus <new-dir> [--seed N] [--width N] [--depth N]
    [--spacing METERS] [--placements N] [--textures N] [--texture-size N] [--alpha-mixed]
    [--skinned-placements N --skinned-mesh <convert-mesh-output-dir>]
    [--previous-records <package.kdl>]
    Defaults: seed 7331, 1025×1025 samples, 2 m, 200000 placements, 96 textures at 512×512.
    Write a loose authoring mount to <new-dir>/source. Texture size must be a power of two (at least 8).
    --alpha-mixed replaces one non-landmark per group of 16 with an alpha panel when its seeded slot exists. Every eighth group uses blend.
    --skinned-placements N replaces exactly N ordinary mesh props. Landmarks and alpha panels stay in place.
    --skinned-mesh supplies a skinned convert-mesh product whose rest geometry starts at local Y=0.
    The mesh pivot is placed at terrain height. Both skin options are required together and N must be positive.";

#[derive(Clone, Copy)]
struct Preset {
    seed: u64,
    dimensions: [u32; 2],
    spacing: f32,
    placements: u32,
    textures: u32,
    texture_size: u32,
    alpha_mixed: bool,
}

impl Default for Preset {
    fn default() -> Self {
        Self {
            seed: 7_331,
            dimensions: [1025; 2],
            spacing: 2.0,
            placements: 200_000,
            textures: 96,
            texture_size: 512,
            alpha_mixed: false,
        }
    }
}

struct Exterior {
    preset: Preset,
    layout: TerrainLayout,
    extent: [f32; 2],
    y_bounds: [f32; 2],
    route_z: f32,
    spawn: Pose,
    lake_min: [f32; 2],
    lake_max: [f32; 2],
}

impl Exterior {
    fn new(preset: Preset) -> Result<Self, Box<dyn Error>> {
        if !preset.spacing.is_finite() || preset.spacing <= 0.0 {
            return Err("--spacing must be positive and finite".into());
        }
        if preset.textures == 0 {
            return Err("--textures must be positive".into());
        }
        if preset.texture_size < PATTERN_SIZE || !preset.texture_size.is_power_of_two() {
            return Err("--texture-size must be a power of two and at least 8".into());
        }

        let layout = TerrainLayout {
            dimensions: preset.dimensions,
            origin: [0.0; 2],
            spacing: preset.spacing,
        };
        let [columns, rows] = layout.page_counts();
        if columns < 8 || rows < 5 {
            return Err(
                "the grid needs at least eight terrain page columns and five rows for flight"
                    .into(),
            );
        }

        let axis_position = |index| (f64::from(preset.spacing) * f64::from(index)) as f32;
        let extent = preset.dimensions.map(|samples| axis_position(samples - 1));
        for (samples, extent) in preset.dimensions.into_iter().zip(extent) {
            if !extent.is_finite() || extent < 4.0 * PROP_MARGIN {
                return Err("each terrain axis must span at least 28 finite meters".into());
            }
            if samples > (1 << f32::MANTISSA_DIGITS) + 1
                || (1..samples).any(|sample| axis_position(sample) <= axis_position(sample - 1))
            {
                return Err(
                    "terrain spacing and dimensions must have distinct f32 coordinates".into(),
                );
            }
        }

        let [start_min, start_max] = layout
            .page_bounds([3, rows / 2])
            .ok_or("terrain flight start page is invalid")?;
        let start_x = start_min[0].midpoint(start_max[0]);
        let route_z = start_min[1].midpoint(start_max[1]);
        let flight_rise = preset.spacing * TerrainLayout::PAGE_CELLS as f32 * 1.75;
        let y_bounds = Y_BOUNDS.map(|limit| limit + (45.0 - flight_rise).max(0.0));
        let route_y = (y_bounds[0].midpoint(y_bounds[1]) + flight_rise).min(y_bounds[1]);
        let forward = Vec3::new(1.0, -1.6, 0.0).normalize();
        let right = forward.cross(Vec3::Y).normalize();
        let rotation =
            Quat::from_mat3(&Mat3::from_cols(right, right.cross(forward), -forward)).to_array();
        let [width, depth] = extent;
        let lake_z = route_z + depth * 0.042;
        Ok(Self {
            preset,
            layout,
            extent,
            y_bounds,
            route_z,
            spawn: Pose {
                translation: [start_x, route_y, route_z],
                rotation,
            },
            lake_min: [width * 0.468, lake_z - depth * 0.025],
            lake_max: [width * 0.562, lake_z + depth * 0.025],
        })
    }

    fn bounds(&self) -> Bounds {
        Bounds {
            min: [0.0, self.y_bounds[0], 0.0],
            max: [self.extent[0], self.y_bounds[1], self.extent[1]],
        }
    }

    fn terrain(&self) -> Result<Terrain, Box<dyn Error>> {
        let [width, depth] = self.layout.dimensions;
        let count = usize::try_from(u64::from(width) * u64::from(depth))?;
        let mut samples = Vec::new();
        samples.try_reserve_exact(count)?;
        for z in 0..depth {
            for x in 0..width {
                let position =
                    [x, z].map(|index| (f64::from(self.layout.spacing) * f64::from(index)) as f32);
                samples.push(self.terrain_sample(position));
            }
        }
        Ok(Terrain {
            origin: self.layout.origin,
            spacing: self.layout.spacing,
            dimensions: self.layout.dimensions,
            samples,
        })
    }

    fn terrain_sample(&self, position: [f32; 2]) -> TerrainSample {
        let [u, v] = std::array::from_fn(|axis| position[axis] / self.extent[axis]);
        let seed = self.preset.seed;
        let macro_height = value_noise(seed, [u * 5.0, v * 5.0]);
        let hills = value_noise(seed ^ 12_139, [u * 17.0, v * 17.0]);
        let detail = value_noise(seed ^ 81_527, [u * 59.0, v * 59.0]);
        let distance = (0..2)
            .map(|axis| {
                let half = (self.lake_max[axis] - self.lake_min[axis]) * 0.5;
                let middle = self.lake_min[axis] + half;
                (position[axis] - middle).abs() / half
            })
            .fold(0.0, f32::max);
        let basin = 1.0 - smooth(((distance - 1.20) / 0.65).clamp(0.0, 1.0));
        let hills_height = macro_height * 19.0 + hills * 6.0 + detail * 1.5;
        let basin_height = -11.0 + detail * 1.5;
        let material = if basin > 0.6 {
            3
        } else if hills > 0.43 {
            2
        } else {
            u16::from(detail > 0.0)
        };
        TerrainSample {
            height: hills_height + (basin_height - hills_height) * basin,
            material,
        }
    }

    fn water(&self) -> WaterSurface {
        let [left, near] = self.lake_min;
        let [right, far] = self.lake_max;
        WaterSurface {
            id: "lake".into(),
            vertices: vec![
                [left, WATER_Y, near],
                [right, WATER_Y, near],
                [right, WATER_Y, far],
                [left, WATER_Y, far],
            ],
            triangles: vec![[0, 2, 1], [0, 3, 2]],
            color: [0.07, 0.34, 0.39],
            opacity: 0.72,
            flow: [0.08, 0.05],
            wave_scale: 5.0,
        }
    }

    fn grass(&self) -> Vec<GrassPatch> {
        let [width, depth] = self.extent;
        let patch = |id, left, right, offset: f32, density, seed| GrassPatch {
            id,
            min: [left, (self.route_z - offset).max(0.0)],
            max: [right, (self.route_z + offset).min(depth)],
            density,
            seed,
            blade_height: [0.27, 0.65],
            blade_width: 0.045,
            color: [0.26, 0.52, 0.19],
            terrain_materials: vec![0, 1],
        };
        let mut patches = vec![patch(
            "route-grass".into(),
            0.0,
            width,
            105.0_f32.min(depth * 0.24),
            0.40,
            self.preset.seed,
        )];
        for (zone, center) in DENSE_CENTERS.into_iter().enumerate() {
            patches.push(patch(
                format!("dense-grass-{zone}"),
                (center - DENSE_HALF_WIDTH) * width,
                (center + DENSE_HALF_WIDTH) * width,
                66.0_f32.min(depth * 0.18),
                2.4,
                mix(self.preset.seed ^ zone as u64),
            ));
        }
        patches
    }
}

fn mix(mut bits: u64) -> u64 {
    bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    bits ^ (bits >> 31)
}

fn unit(bits: u64) -> f32 {
    (bits >> 40) as f32 / ((1u32 << 24) as f32)
}

fn smooth(value: f32) -> f32 {
    value * value * (3.0 - 2.0 * value)
}

fn value_noise(seed: u64, [x, z]: [f32; 2]) -> f32 {
    let corner = |dx, dz| {
        let x = x as u64 + dx;
        let z = z as u64 + dz;
        unit(mix(seed ^ (x << 32) ^ z)) * 2.0 - 1.0
    };
    let u = smooth(x.fract());
    let v = smooth(z.fract());
    let near = corner(0u64, 0u64) * (1.0 - u) + corner(1, 0) * u;
    let far = corner(0, 1) * (1.0 - u) + corner(1, 1) * u;
    near * (1.0 - v) + far * v
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Prop {
    Landmark,
    Obelisk,
    Sculpture,
}

impl Prop {
    const ALL: [Self; 3] = [Self::Landmark, Self::Obelisk, Self::Sculpture];

    fn mesh(index: u32) -> Self {
        if index.is_multiple_of(4) {
            Self::Sculpture
        } else {
            Self::Obelisk
        }
    }

    fn id(self, texture: u32) -> String {
        let name = match self {
            Self::Landmark => "landmark",
            Self::Obelisk => "obelisk",
            Self::Sculpture => "sculpture",
        };
        format!("{name}-{texture:06}")
    }

    fn geometry(self, meshes: &[MeshAsset]) -> AuthoredGeometry {
        match self {
            Self::Landmark => AuthoredGeometry::Primitive(Primitive::Box {
                size: LANDMARK_SIZE,
            }),
            Self::Obelisk => AuthoredGeometry::Mesh(meshes[0].key.clone()),
            Self::Sculpture => AuthoredGeometry::Mesh(meshes[1].key.clone()),
        }
    }

    fn ground_offset(self, mesh_offsets: [f32; 2]) -> f32 {
        match self {
            Self::Landmark => LANDMARK_SIZE[1] * 0.5,
            Self::Obelisk => mesh_offsets[0],
            Self::Sculpture => mesh_offsets[1],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AlphaPanel {
    Masked,
    Blended,
}

impl AlphaPanel {
    const ALL: [Self; 2] = [Self::Masked, Self::Blended];

    fn in_block(seed: u64, block: u32) -> (u32, Self) {
        let offset = (mix(seed ^ u64::from(block) ^ 0x8abe_7283_2bfb_1279)
            % u64::from(ALPHA_BLOCK_SIZE)) as u32;
        let panel = if (block + 1).is_multiple_of(BLEND_BLOCK_INTERVAL) {
            Self::Blended
        } else {
            Self::Masked
        };
        (block * ALPHA_BLOCK_SIZE + offset, panel)
    }

    fn at(seed: u64, index: u32) -> Option<Self> {
        let (selected, panel) = Self::in_block(seed, index / ALPHA_BLOCK_SIZE);
        (selected == index).then_some(panel)
    }

    fn count(seed: u64, props: u32) -> u32 {
        let blocks = props / ALPHA_BLOCK_SIZE;
        let (selected, _) = Self::in_block(seed, blocks);
        blocks + u32::from(selected < props)
    }

    fn id(self) -> &'static str {
        match self {
            Self::Masked => "masked-panel",
            Self::Blended => "blended-panel",
        }
    }

    fn base(
        self,
        records: &mut NativeAuthoring,
        lattice: &RecordKey,
    ) -> Result<RecordBase, WorldError> {
        let (color, alpha, texture) = match self {
            Self::Masked => (
                [1.0; 3],
                BaseAlpha::Mask { cutoff: 0.5 },
                Some(lattice.clone()),
            ),
            Self::Blended => ([0.94, 0.22, 0.31], BaseAlpha::Blend { opacity: 0.55 }, None),
        };
        records.base(
            self.id(),
            None,
            AuthoredGeometry::Primitive(Primitive::Box { size: PANEL_SIZE }),
            AuthoredMaterial {
                color,
                alpha,
                base_color_texture: texture,
                ..AuthoredMaterial::default()
            },
        )
    }
}

struct SkinnedOptions<'a> {
    count: NonZeroU32,
    mesh_product: &'a Path,
}

#[derive(Clone, Copy)]
struct SkinnedSelection {
    count: NonZeroU32,
    eligible: u32,
}

impl SkinnedSelection {
    fn new(preset: Preset, count: NonZeroU32) -> Result<Self, Box<dyn Error>> {
        let props = preset.placements.saturating_sub(preset.textures);
        let panels = if preset.alpha_mixed {
            AlphaPanel::count(preset.seed, props)
        } else {
            0
        };
        let eligible = props - panels;
        if count.get() > eligible {
            return Err(format!(
                "--skinned-placements requests {count} placements but only {eligible} ordinary mesh props are eligible"
            )
            .into());
        }
        Ok(Self { count, eligible })
    }

    fn contains(self, seed: u64, rank: u32) -> bool {
        let count = u64::from(self.count.get());
        let eligible = u64::from(self.eligible);
        let rank = u64::from(rank);
        // Select one rank per equal-sized stratum. A seeded offset keeps the selection from
        // coinciding with the repeating density zones and mesh types.
        let slot = ((rank + 1) * count - 1) / eligible;
        let start = slot * eligible / count;
        let end = (slot + 1) * eligible / count;
        rank == start + mix(seed ^ slot ^ 0xc7b7_2f69_0613_02dd) % (end - start)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlacementKind {
    Textured(Prop),
    Panel(AlphaPanel),
    Skinned,
}

impl PlacementKind {
    fn id(self, texture: u32) -> String {
        match self {
            Self::Textured(prop) => prop.id(texture),
            Self::Panel(panel) => panel.id().into(),
            Self::Skinned => SKINNED_PROP.into(),
        }
    }

    fn ground_offset(self, mesh_offsets: [f32; 2]) -> f32 {
        match self {
            Self::Textured(prop) => prop.ground_offset(mesh_offsets),
            Self::Panel(_) => PANEL_SIZE[1] * 0.5,
            Self::Skinned => 0.0,
        }
    }
}

fn placement_kinds(
    preset: Preset,
    skinned: Option<SkinnedSelection>,
) -> impl Iterator<Item = PlacementKind> {
    let mut eligible_rank = 0;
    (0..preset.placements).map(move |index| {
        let Some(mesh_index) = index.checked_sub(preset.textures) else {
            return PlacementKind::Textured(Prop::Landmark);
        };
        if preset.alpha_mixed
            && let Some(panel) = AlphaPanel::at(preset.seed, mesh_index)
        {
            return PlacementKind::Panel(panel);
        }
        let rank = eligible_rank;
        eligible_rank += 1;
        if skinned.is_some_and(|selection| selection.contains(preset.seed, rank)) {
            PlacementKind::Skinned
        } else {
            PlacementKind::Textured(Prop::mesh(mesh_index))
        }
    })
}

struct Placements<'a> {
    exterior: &'a Exterior,
    terrain: &'a Terrain,
    mesh_offsets: [f32; 2],
    skinned: Option<SkinnedPlacements<'a>>,
}

#[derive(Clone, Copy)]
struct SkinnedPlacements<'a> {
    selection: SkinnedSelection,
    mesh: &'a MeshAsset,
}

impl Placements<'_> {
    fn placement(&self, index: u32, kind: PlacementKind) -> Option<Placement> {
        let scene = self.exterior;
        let [width, depth] = scene.extent;
        let textures = scene.preset.textures;
        let key = mix(scene.preset.seed.wrapping_add(u64::from(index)));
        let x_roll = unit(key);
        let z_roll = unit(mix(key ^ 0x5828_35c5_0425_a66b));
        let zones = DENSE_CENTERS.len() as u64;
        let (texture, x, z) = if index < textures {
            let zone = (u64::from(index) * zones / u64::from(textures)) as usize;
            let center = DENSE_CENTERS[zone];
            (
                index,
                width * (center + (2.0 * x_roll - 1.0) * DENSE_HALF_WIDTH),
                scene.route_z + (2.0 * z_roll - 1.0) * 43.0_f32.min(depth * 0.18),
            )
        } else {
            let mesh_index = index - textures;
            let zone = (u64::from(mesh_index) / 8 % zones) as usize;
            let dense = mesh_index % 8 != 7;
            let (x, z) = if dense {
                (
                    width * (DENSE_CENTERS[zone] + (2.0 * x_roll - 1.0) * DENSE_HALF_WIDTH),
                    scene.route_z + (2.0 * z_roll - 1.0) * 82.0_f32.min(depth * 0.24),
                )
            } else {
                (width * x_roll, depth * z_roll)
            };
            let zone = if dense {
                zone as u64
            } else {
                ((f64::from(x_roll) * zones as f64) as u64).min(zones - 1)
            };
            let start = zone * u64::from(textures) / zones;
            let end = (zone + 1) * u64::from(textures) / zones;
            let texture = (start + mix(key ^ 0x31b5_99a0_aa14_59e1) % (end - start).max(1)) as u32;
            (texture, x, z)
        };

        let x = x.clamp(PROP_MARGIN, width - PROP_MARGIN);
        let z = if (scene.lake_min[0]..=scene.lake_max[0]).contains(&x)
            && (scene.lake_min[1]..=scene.lake_max[1]).contains(&z)
        {
            scene.lake_min[1] - (z - scene.lake_min[1]) - PROP_MARGIN
        } else {
            z
        }
        .clamp(PROP_MARGIN, depth - PROP_MARGIN);
        let y = self.terrain.surface_at([x, z])?.height + kind.ground_offset(self.mesh_offsets);
        let quarter_turns = (key >> 37 & 3) as usize;
        let rotation = [
            Quat::IDENTITY,
            Quat::from_xyzw(
                0.0,
                std::f32::consts::FRAC_1_SQRT_2,
                0.0,
                std::f32::consts::FRAC_1_SQRT_2,
            ),
            Quat::from_xyzw(0.0, 1.0, 0.0, 0.0),
            Quat::from_xyzw(
                0.0,
                -std::f32::consts::FRAC_1_SQRT_2,
                0.0,
                std::f32::consts::FRAC_1_SQRT_2,
            ),
        ][quarter_turns]
            .to_array();
        Some(Placement {
            id: format!("prop-{index:010}"),
            pose: Pose {
                translation: [x, y, z],
                rotation,
            },
            base: kind.id(texture),
            marker: None,
            origin: None,
        })
    }
}

impl Serialize for Placements<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let preset = self.exterior.preset;
        let bounds = self.exterior.bounds();
        let count = preset.placements;
        let selection = self.skinned.map(|skinned| skinned.selection);
        let mut sequence = serializer.serialize_seq(Some(count as usize))?;
        for (index, kind) in (0..count).zip(placement_kinds(preset, selection)) {
            let placement = self.placement(index, kind).ok_or_else(|| {
                serde::ser::Error::custom(format!("prop-{index:010} missed the terrain"))
            })?;
            if kind == PlacementKind::Skinned {
                let mesh = self.skinned.expect("skinned kind needs a mesh").mesh;
                let fits = mesh.fits(bounds, placement.pose).map_err(|error| {
                    serde::ser::Error::custom(format!(
                        "invalid skinned placement {WORLD}/{} with mesh {}: {error}",
                        placement.id, mesh.id,
                    ))
                })?;
                if !fits {
                    return Err(serde::ser::Error::custom(format!(
                        "skinned placement {WORLD}/{} with mesh {} extends outside its space",
                        placement.id, mesh.id,
                    )));
                }
            }
            sequence.serialize_element(&placement)?;
        }
        sequence.end()
    }
}

#[derive(Serialize)]
struct ExteriorScene<'a> {
    version: u32,
    space: &'static str,
    terrain: &'a Terrain,
    placements: Placements<'a>,
    sun: Sun,
    water_surfaces: [WaterSurface; 1],
    grass_patches: Vec<GrassPatch>,
}

fn texture_asset(index: u32, size: u32) -> TextureAsset {
    let id = format!("paint-{index:06}");
    TextureAsset {
        format: mundus_world::TextureFormat::BaseColorSrgb,
        key: format!("world/{WORLD}/textures/{id}.rgba8"),
        id,
        width: size,
        height: size,
    }
}

type Rgba = [u8; 4];
type PaintPattern = [[Rgba; PATTERN_SIZE as usize]; PATTERN_SIZE as usize];

fn paint_pattern(seed: u64, index: u32) -> PaintPattern {
    let key = mix(seed ^ u64::from(index));
    let colors = [
        [81, 116, 105],
        [140, 110, 78],
        [145, 87, 65],
        [95, 115, 146],
        [116, 104, 146],
        [145, 130, 83],
        [103, 129, 77],
        [153, 110, 114],
    ];
    let color = colors[key as usize % colors.len()];
    let mut pattern = std::array::from_fn(|z| {
        std::array::from_fn(|x| {
            let shade = if (x / 2 + z / 2 + (key >> 3) as usize % 2).is_multiple_of(2) {
                21
            } else {
                0
            };
            let seam = if z == 3 || x == 3 { 19 } else { 0 };
            [
                color[0] + shade - seam,
                color[1] + shade - seam,
                color[2] + shade - seam,
                255,
            ]
        })
    });
    // Two paint chips encode the material ordinal so every base level is distinct.
    let [a, b, c, d] = (index ^ seed as u32).to_le_bytes();
    pattern[0][0] = [a, b, c, 255];
    pattern[0][1] = [d, color[1], color[2], 255];
    pattern
}

fn paint_pixel(pattern: &PaintPattern, size: u32, [x, y]: [u32; 2]) -> Rgba {
    if size >= PATTERN_SIZE {
        let scale = size / PATTERN_SIZE;
        return pattern[(y / scale) as usize][(x / scale) as usize];
    }
    let span = (PATTERN_SIZE / size) as usize;
    let mut channels = [0u16; 4];
    for row in &pattern[y as usize * span..(y as usize + 1) * span] {
        for pixel in &row[x as usize * span..(x as usize + 1) * span] {
            for (sum, channel) in channels.iter_mut().zip(pixel) {
                *sum += u16::from(*channel);
            }
        }
    }
    let count = (span * span) as u16;
    channels.map(|sum| ((sum + count / 2) / count) as u8)
}

fn write_texture(out: &mut impl Write, size: u32, pattern: &PaintPattern) -> io::Result<()> {
    let width = usize::try_from(u64::from(size) * 4)
        .map_err(|_| io::Error::other("texture row exceeds the address space"))?;
    let mut row = Vec::new();
    row.try_reserve_exact(width).map_err(io::Error::other)?;
    row.resize(width, 0);
    let mut mip = size;
    while mip > 0 {
        for y in 0..mip {
            let scanline = &mut row[..mip as usize * 4];
            for (x, rgba) in scanline.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                *rgba = paint_pixel(pattern, mip, [x as u32, y]);
            }
            out.write_all(scanline)?;
        }
        mip /= 2;
    }
    Ok(())
}

fn create_record(root: &Path, key: &str) -> io::Result<BufWriter<File>> {
    let path = root.join(key);
    fs::create_dir_all(path.parent().expect("world records have a parent"))?;
    Ok(BufWriter::new(File::create_new(path)?))
}

fn write_record(root: &Path, key: &str, record: &impl Serialize) -> Result<(), Box<dyn Error>> {
    let mut writer = create_record(root, key)?;
    serde_json::to_writer(&mut writer, record)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

fn require_fresh_output(root: &Path) -> io::Result<()> {
    match fs::symlink_metadata(root) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("corpus output {} already exists", root.display()),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn load_mesh_templates() -> Result<(Vfs, [MeshAsset; 2]), Box<dyn Error>> {
    let library = Vfs::new(vec![Mount::loose(Path::new(PORTAL_LAB))?]);
    let index = WorldIndex::from_bytes(&library.read(WORLD_INDEX_KEY)?)?;
    let mesh = |id| {
        index
            .meshes
            .iter()
            .find(|mesh| mesh.id == id)
            .cloned()
            .ok_or_else(|| format!("Portal Lab is missing the {id} mesh template"))
    };
    Ok((library, [mesh(MESHES[0])?, mesh(MESHES[1])?]))
}

fn load_lattice_template() -> Result<(Vfs, TextureAsset), Box<dyn Error>> {
    let library = Vfs::new(vec![Mount::loose(Path::new(ALPHA_LAB))?]);
    let index = WorldIndex::from_bytes(&library.read(WORLD_INDEX_KEY)?)?;
    let texture = index
        .textures
        .into_iter()
        .find(|texture| texture.id == LATTICE_TEXTURE)
        .ok_or("Alpha Lab is missing the jade-lattice texture template")?;
    if [texture.width, texture.height] != [LATTICE_TEXTURE_SIZE; 2] {
        return Err("Alpha Lab jade-lattice template must be 128×128".into());
    }
    Ok((library, texture))
}

fn load_skinned_mesh(product: &Path) -> Result<(MeshAsset, Vec<u8>), Box<dyn Error>> {
    let mut asset: MeshAsset =
        serde_json::from_reader(BufReader::new(File::open(product.join("mesh.json"))?))?;
    asset.validate()?;
    if asset.skin.is_none() {
        return Err("--skinned-mesh must be a skinned convert-mesh product".into());
    }
    let library = Vfs::new(vec![Mount::loose(&product.join("payload"))?]);
    let range = asset.range(0).expect("validated skinned LOD");
    let bytes = library
        .read_range_exact_measured(&asset.key, range.clone(), range.end)?
        .bytes;
    let geometry = asset.decode_lod(0, &bytes)?;
    let rest_bottom = geometry
        .vertices
        .iter()
        .map(|vertex| vertex.position[1])
        .fold(f32::INFINITY, f32::min);
    if rest_bottom != 0.0 {
        return Err("--skinned-mesh rest geometry must have its bottom at local Y=0".into());
    }
    asset.key = format!("world/{WORLD}/meshes/{}.mesh", asset.id);
    Ok((asset, bytes))
}

fn generate_with_records(
    root: &Path,
    preset: Preset,
    skinned_options: Option<SkinnedOptions<'_>>,
    previous: Option<&Path>,
) -> Result<(), Box<dyn Error>> {
    let exterior = Exterior::new(preset)?;
    let selection = skinned_options
        .as_ref()
        .map(|options| SkinnedSelection::new(preset, options.count))
        .transpose()?;
    let skinned = skinned_options
        .map(|options| load_skinned_mesh(options.mesh_product))
        .transpose()?;
    let mut texture_bytes = TextureLayout::new(preset.texture_size, preset.texture_size)
        .and_then(|layout| layout.byte_len().checked_mul(u64::from(preset.textures)))
        .ok_or("unique texture byte total overflows")?;
    let (library, templates) = load_mesh_templates()?;
    let mesh_offsets = templates.each_ref().map(|mesh| -mesh.bounds.min[1]);
    let meshes = templates.each_ref().map(|template| {
        let mut mesh = template.clone();
        mesh.key = format!("world/{WORLD}/meshes/{}.mesh", mesh.id);
        mesh
    });
    let mut meshes = Vec::from(meshes);
    let mut textures: Vec<_> = (0..preset.textures)
        .map(|slot| texture_asset(slot, preset.texture_size))
        .collect();
    let mut records = NativeAuthoring::from_previous(PACKAGE.parse()?, previous)?;
    let mut record_bases = Vec::new();
    for (slot, texture) in textures.iter().enumerate() {
        let texture = records.texture(&texture.id, texture)?;
        for prop in Prop::ALL {
            record_bases.push(records.base(
                &prop.id(slot as u32),
                None,
                prop.geometry(&meshes),
                AuthoredMaterial {
                    base_color_texture: Some(texture.clone()),
                    ..AuthoredMaterial::default()
                },
            )?);
        }
    }
    let lattice = preset.alpha_mixed.then(load_lattice_template).transpose()?;
    let lattice_bytes = TextureLayout::new(LATTICE_TEXTURE_SIZE, LATTICE_TEXTURE_SIZE)
        .unwrap()
        .byte_len();
    if let Some((_, template)) = &lattice {
        let mut texture = template.clone();
        texture.key = format!("world/{WORLD}/textures/{}.rgba8", texture.id);
        let texture_key = records.texture(&texture.id, &texture)?;
        textures.push(texture);
        for panel in AlphaPanel::ALL {
            record_bases.push(panel.base(&mut records, &texture_key)?);
        }
        texture_bytes = texture_bytes
            .checked_add(lattice_bytes)
            .ok_or("unique texture byte total overflows")?;
    }
    if let Some((mesh, _)) = &skinned {
        record_bases.push(records.base(
            SKINNED_PROP,
            None,
            AuthoredGeometry::Mesh(mesh.key.clone()),
            AuthoredMaterial {
                color: [0.94, 0.52, 0.19],
                ..AuthoredMaterial::default()
            },
        )?);
        meshes.push(mesh.clone());
    }
    let mesh_bytes = meshes
        .iter()
        .try_fold(0u64, |total, mesh| total.checked_add(mesh.byte_len()?))
        .ok_or("unique mesh byte total overflows")?;
    let index = WorldIndex {
        version: mundus_world::WORLD_INDEX_FORMAT_VERSION,
        record_bases,
        representation: WorldRepresentation::Authoring,
        id: WORLD.into(),
        spawn: SpawnPoint {
            space: WORLD.into(),
            pose: exterior.spawn,
        },
        spaces: vec![Space {
            id: WORLD.into(),
            scene: SCENE_KEY.into(),
            bounds: exterior.bounds(),
        }],
        portals: Vec::new(),
        textures,
        meshes,
    };
    WorldIndex::from_bytes(&serde_json::to_vec(&index)?)?;

    require_fresh_output(root)?;
    let parent = root
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let stage = tempfile::Builder::new()
        .prefix(".exterior-stress-")
        .tempdir_in(parent)?;
    let source = stage.path().join("source");
    let terrain = exterior.terrain()?;
    let scene = ExteriorScene {
        version: WORLD_FORMAT_VERSION,
        space: WORLD,
        terrain: &terrain,
        placements: Placements {
            exterior: &exterior,
            terrain: &terrain,
            mesh_offsets,
            skinned: selection.map(|selection| SkinnedPlacements {
                selection,
                mesh: index.meshes.last().expect("skinned mesh was appended"),
            }),
        },
        sun: Sun {
            direction: [0.58, -0.78, -0.36],
            color: [1.0, 0.98, 0.94],
            illuminance: 6_300.0,
            shadows: true,
            shadow_distance: 135.0,
        },
        water_surfaces: [exterior.water()],
        grass_patches: exterior.grass(),
    };
    write_record(&source, SCENE_KEY, &scene)?;

    for (template, mesh) in templates.iter().zip(&index.meshes) {
        let mut payload = create_record(&source, &mesh.key)?;
        library.copy_exact_to(&template.key, mesh.byte_len().unwrap(), &mut payload)?;
        payload.flush()?;
    }
    if let Some((mesh, bytes)) = skinned {
        let mut payload = create_record(&source, &mesh.key)?;
        payload.write_all(&bytes)?;
        payload.flush()?;
    }
    for (slot, texture) in index
        .textures
        .iter()
        .take(preset.textures as usize)
        .enumerate()
    {
        let mut writer = create_record(&source, &texture.key)?;
        write_texture(
            &mut writer,
            texture.width,
            &paint_pattern(preset.seed, slot as u32),
        )?;
        writer.flush()?;
    }

    if let Some((library, template)) = lattice {
        let texture = index.textures.last().expect("lattice texture was appended");
        let mut writer = create_record(&source, &texture.key)?;
        library.copy_exact_to(&template.key, lattice_bytes, &mut writer)?;
        writer.flush()?;
    }

    write_record(&source, WORLD_INDEX_KEY, &index)?;
    records.write(&source, true)?;
    let assets = Vfs::new(vec![Mount::loose(&source)?]);
    open_generated_catalog(&index, &assets)?;
    let scene_bytes = fs::metadata(source.join(SCENE_KEY))?.len();
    require_fresh_output(root)?;
    fs::rename(stage.path(), root)?;

    let (mut landmarks, mut obelisks, mut sculptures) = (0u32, 0u32, 0u32);
    let (mut masked, mut blended, mut skinned) = (0u32, 0u32, 0u32);
    for kind in placement_kinds(preset, selection) {
        match kind {
            PlacementKind::Textured(Prop::Landmark) => landmarks += 1,
            PlacementKind::Textured(Prop::Obelisk) => obelisks += 1,
            PlacementKind::Textured(Prop::Sculpture) => sculptures += 1,
            PlacementKind::Panel(AlphaPanel::Masked) => masked += 1,
            PlacementKind::Panel(AlphaPanel::Blended) => blended += 1,
            PlacementKind::Skinned => skinned += 1,
        }
    }
    println!(
        "world={WORLD} terrain={:?} spacing={} seed={} scene_bytes={scene_bytes}\n         placements={} landmarks={landmarks} obelisk_instances={obelisks} sculpture_instances={sculptures} unique_meshes={} mesh_bytes={mesh_bytes}\n         unique_textures={} texture_size={} texture_bytes={texture_bytes} grass_patches={} water_surfaces=1",
        preset.dimensions,
        preset.spacing,
        preset.seed,
        preset.placements,
        index.meshes.len(),
        index.textures.len(),
        preset.texture_size,
        scene.grass_patches.len(),
    );
    if preset.alpha_mixed {
        println!(
            "masked_panel_instances={masked} blended_panel_instances={blended} mask_texture_size={LATTICE_TEXTURE_SIZE}"
        );
    }
    if selection.is_some() {
        println!("skinned_instances={skinned}");
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args_os().skip(1);
    let Some(root) = args.next() else {
        return Err(USAGE.into());
    };
    if root == "--help" {
        println!("{USAGE}");
        return Ok(());
    }
    let mut preset = Preset::default();
    let mut skinned_count = None;
    let mut mesh_product = None;
    let mut previous_records = None;
    while let Some(flag) = args.next() {
        if flag == "--alpha-mixed" {
            preset.alpha_mixed = true;
            continue;
        }
        let value = args
            .next()
            .ok_or_else(|| format!("{flag:?} requires a value"))?;
        if flag == "--skinned-mesh" {
            mesh_product = Some(PathBuf::from(value));
            continue;
        }
        if flag == "--previous-records" {
            previous_records = Some(PathBuf::from(value));
            continue;
        }
        let value = value.to_str().ok_or("option values must be UTF-8")?;
        match flag.to_str() {
            Some("--seed") => preset.seed = value.parse()?,
            Some("--width") => preset.dimensions[0] = value.parse()?,
            Some("--depth") => preset.dimensions[1] = value.parse()?,
            Some("--spacing") => preset.spacing = value.parse()?,
            Some("--placements") => preset.placements = value.parse()?,
            Some("--textures") => preset.textures = value.parse()?,
            Some("--texture-size") => preset.texture_size = value.parse()?,
            Some("--skinned-placements") => skinned_count = Some(value.parse::<NonZeroU32>()?),
            _ => return Err(format!("unknown option {flag:?}\n{USAGE}").into()),
        }
    }
    let skinned_options = match (skinned_count, mesh_product.as_deref()) {
        (None, None) => None,
        (Some(count), Some(mesh_product)) => Some(SkinnedOptions {
            count,
            mesh_product,
        }),
        _ => return Err("--skinned-placements and --skinned-mesh must be used together".into()),
    };
    generate_with_records(
        Path::new(&root),
        preset,
        skinned_options,
        previous_records.as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use mundus_world::{
        BaseGeometry, MeshLod, MeshSkin, MeshVertex, NativeWorld, SkinJoint, SkinLayout, SkinRig,
        SpaceScene, VertexInfluences,
    };
    use std::sync::Arc;

    fn generate(
        root: &Path,
        preset: Preset,
        skin: Option<SkinnedOptions<'_>>,
    ) -> Result<(), Box<dyn Error>> {
        generate_with_records(root, preset, skin, None)
    }

    fn generated_world(root: &Path) -> NativeWorld {
        let assets = Vfs::new(vec![Mount::loose(&root.join("source")).unwrap()]);
        let index =
            Arc::new(WorldIndex::from_bytes(&assets.read(WORLD_INDEX_KEY).unwrap()).unwrap());
        let catalog = open_generated_catalog(&index, &assets).unwrap();
        NativeWorld::new(index, catalog).unwrap()
    }

    fn skinned_product(product: &Path, positions: [[f32; 3]; 3], rest: Pose) -> MeshAsset {
        let vertices = positions.map(|position| MeshVertex {
            position,
            normal: [0.0, 0.0, 1.0],
            uv: [0.0; 2],
        });
        let influence = VertexInfluences {
            joints: [0; 4],
            weights: [1.0, 0.0, 0.0, 0.0],
        };
        let skin = MeshSkin {
            influences: vec![influence; vertices.len()],
            rig: SkinRig {
                joints: vec![SkinJoint { parent: None, rest }],
                duration: 1.0,
                tracks: Vec::new(),
                playback: Default::default(),
            },
        };
        let (bounds, palette_translation_bound) = skin.bounds_and_palette(&vertices).unwrap();
        let rig = serde_json::to_vec(&skin.rig).unwrap();
        let mesh = MeshAsset {
            tangents: false,
            id: "test-branch".into(),
            key: "world/exterior-stress/meshes/test-branch.mesh".into(),
            bounds,
            lods: vec![MeshLod {
                vertices: 3,
                indices: 3,
                error: 0.0,
            }],
            skin: Some(SkinLayout {
                joint_count: 1,
                rig_bytes: rig.len() as u64,
                palette_translation_bound,
            }),
        };
        write_record(product, "mesh.json", &mesh).unwrap();
        let mut payload = create_record(&product.join("payload"), &mesh.key).unwrap();
        for vertex in vertices {
            for value in vertex
                .position
                .into_iter()
                .chain(vertex.normal)
                .chain(vertex.uv)
            {
                payload.write_all(&value.to_le_bytes()).unwrap();
            }
            for joint in influence.joints {
                payload.write_all(&joint.to_le_bytes()).unwrap();
            }
            for weight in influence.weights {
                payload.write_all(&weight.to_le_bytes()).unwrap();
            }
        }
        for index in [0u32, 1, 2] {
            payload.write_all(&index.to_le_bytes()).unwrap();
        }
        payload.write_all(&rig).unwrap();
        payload.flush().unwrap();
        mesh
    }

    fn two_placements() -> Preset {
        Preset {
            dimensions: [129, 81],
            textures: 1,
            texture_size: 8,
            placements: 2,
            ..Preset::default()
        }
    }

    fn expect_skinned_bounds_error(root: &Path, product: &Path, preset: Preset) {
        let error = generate(
            root,
            preset,
            Some(SkinnedOptions {
                count: NonZeroU32::new(1).unwrap(),
                mesh_product: product,
            }),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("prop-0000000001"), "{error}");
        assert!(error.contains("test-branch"), "{error}");
        assert!(error.contains("outside"), "{error}");
        assert_eq!(root.parent().unwrap().read_dir().unwrap().count(), 1);
        assert!(!root.exists());
    }

    #[test]
    fn tall_grounded_skin_does_not_publish_an_out_of_bounds_world() {
        let temp = tempfile::tempdir().unwrap();
        let product = temp.path().join("mesh");
        skinned_product(
            &product,
            [[0.0; 3], [1.0, 0.0, 0.0], [0.0, 200.0, 0.0]],
            Pose::IDENTITY,
        );
        expect_skinned_bounds_error(&temp.path().join("world"), &product, two_placements());
    }

    #[test]
    fn rotated_skin_uses_its_transformed_bounds_at_the_space_edge() {
        let temp = tempfile::tempdir().unwrap();
        let product = temp.path().join("mesh");
        let mesh = skinned_product(
            &product,
            [[12.0, 0.0, 0.0], [13.0, 0.0, 0.0], [12.0, 1.0, 0.0]],
            Pose {
                translation: [12.0, 0.0, 0.0],
                ..Pose::IDENTITY
            },
        );
        let preset = Preset {
            seed: 10,
            spacing: 0.4,
            ..two_placements()
        };
        let exterior = Exterior::new(preset).unwrap();
        let terrain = exterior.terrain().unwrap();
        let placement = Placements {
            exterior: &exterior,
            terrain: &terrain,
            mesh_offsets: [0.0; 2],
            skinned: None,
        }
        .placement(1, PlacementKind::Skinned)
        .unwrap();
        assert_eq!(placement.pose.translation[0], PROP_MARGIN);
        assert!(
            mesh.fits(
                exterior.bounds(),
                Pose {
                    rotation: Pose::IDENTITY.rotation,
                    ..placement.pose
                },
            )
            .unwrap()
        );
        assert!(!mesh.fits(exterior.bounds(), placement.pose).unwrap());
        expect_skinned_bounds_error(&temp.path().join("world"), &product, preset);
    }

    #[test]
    fn skin_selection_spreads_exact_count_across_eligible_placements() {
        let preset = Preset {
            placements: 156,
            textures: 12,
            alpha_mixed: true,
            ..Preset::default()
        };
        let selection = SkinnedSelection::new(preset, NonZeroU32::new(27).unwrap()).unwrap();
        let scan = || placement_kinds(preset, Some(selection)).collect::<Vec<_>>();
        let mixed = scan();
        let original = placement_kinds(preset, None).collect::<Vec<_>>();
        assert_eq!(mixed, scan());

        let mut eligible_rank = 0;
        let mut selected = Vec::new();
        for (before, after) in original.into_iter().zip(mixed) {
            if matches!(
                before,
                PlacementKind::Textured(Prop::Obelisk | Prop::Sculpture)
            ) {
                if after == PlacementKind::Skinned {
                    selected.push(eligible_rank);
                } else {
                    assert_eq!(before, after);
                }
                eligible_rank += 1;
            } else {
                assert_eq!(before, after);
            }
        }
        assert_eq!(eligible_rank, 135);
        assert_eq!(selected.len(), 27);
        for (slot, rank) in selected.into_iter().enumerate() {
            assert!((5 * slot..5 * (slot + 1)).contains(&rank));
        }
    }

    #[test]
    fn skin_selection_rejects_more_placements_than_are_eligible() {
        let preset = Preset {
            placements: 28,
            textures: 12,
            alpha_mixed: true,
            ..Preset::default()
        };
        assert!(SkinnedSelection::new(preset, NonZeroU32::new(15).unwrap()).is_ok());
        assert!(SkinnedSelection::new(preset, NonZeroU32::new(16).unwrap()).is_err());
        assert!(
            SkinnedSelection::new(
                Preset {
                    placements: 10,
                    ..preset
                },
                NonZeroU32::new(1).unwrap()
            )
            .is_err()
        );
    }

    #[test]
    fn skin_replacements_keep_original_poses_on_the_terrain() {
        let temp = tempfile::tempdir().unwrap();
        let mesh = skinned_product(
            temp.path(),
            [[0.0; 3], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            Pose::IDENTITY,
        );
        let preset = Preset {
            dimensions: [129, 81],
            placements: 156,
            textures: 12,
            alpha_mixed: true,
            ..Preset::default()
        };
        let exterior = Exterior::new(preset).unwrap();
        let terrain = exterior.terrain().unwrap();
        let original = Placements {
            exterior: &exterior,
            terrain: &terrain,
            mesh_offsets: [0.65, 0.5],
            skinned: None,
        };
        let mixed = Placements {
            skinned: Some(SkinnedPlacements {
                selection: SkinnedSelection::new(preset, NonZeroU32::new(27).unwrap()).unwrap(),
                mesh: &mesh,
            }),
            ..original
        };
        let read = |placements: &Placements<'_>| -> Vec<Placement> {
            serde_json::from_slice(&serde_json::to_vec(placements).unwrap()).unwrap()
        };
        let original = read(&original);
        let mixed = read(&mixed);
        assert_eq!(original.len(), mixed.len());
        let mut count = 0;
        for (before, after) in original.iter().zip(mixed) {
            if after.base != SKINNED_PROP {
                assert_eq!(before, &after);
                continue;
            }
            count += 1;
            let [x, y, z] = after.pose.translation;
            assert_eq!(after.id, before.id);
            assert_eq!(after.pose.rotation, before.pose.rotation);
            assert_eq!(
                [x, z],
                [before.pose.translation[0], before.pose.translation[2]]
            );
            assert_eq!(y, terrain.surface_at([x, z]).unwrap().height);
        }
        assert_eq!(count, 27);
    }

    #[test]
    fn mixed_alpha_replaces_only_selected_non_landmarks_in_place() {
        let temp = tempfile::tempdir().unwrap();
        let opaque = temp.path().join("opaque");
        let mixed = temp.path().join("mixed");
        let short = temp.path().join("short");
        let preset = Preset {
            dimensions: [129, 81],
            textures: 12,
            texture_size: 16,
            placements: 156,
            ..Preset::default()
        };
        generate(&opaque, preset, None).unwrap();
        let preset = Preset {
            alpha_mixed: true,
            ..preset
        };
        generate(&mixed, preset, None).unwrap();
        generate(
            &short,
            Preset {
                placements: 43,
                ..preset
            },
            None,
        )
        .unwrap();

        let read = |root: &Path, key: &str| fs::read(root.join("source").join(key)).unwrap();
        let index = generated_world(&mixed);
        let original_index = WorldIndex::from_bytes(&read(&opaque, WORLD_INDEX_KEY)).unwrap();
        assert_eq!(read(&mixed, WORLD_INDEX_KEY), read(&short, WORLD_INDEX_KEY));
        assert_eq!(index.spawn, original_index.spawn);
        assert_eq!(index.spaces, original_index.spaces);
        assert_eq!(index.meshes, original_index.meshes);
        assert_eq!(index.textures.len(), original_index.textures.len() + 1);
        assert_eq!(
            index.textures[..preset.textures as usize],
            original_index.textures[..]
        );
        let lattice = index.textures.last().unwrap();
        assert_eq!(lattice.id, "jade-lattice");
        assert_eq!([lattice.width, lattice.height], [128, 128]);
        let (library, template) = load_lattice_template().unwrap();
        assert_eq!(
            read(&mixed, &lattice.key),
            library.read(&template.key).unwrap()
        );

        let original = SpaceScene::from_bytes(&read(&opaque, SCENE_KEY)).unwrap();
        let mixed = SpaceScene::from_bytes(&read(&mixed, SCENE_KEY)).unwrap();
        let short = SpaceScene::from_bytes(&read(&short, SCENE_KEY)).unwrap();
        let space = index.space(WORLD).unwrap();
        index.check_scene(space, &mixed).unwrap();
        index.check_scene(space, &short).unwrap();
        assert_eq!(short.placements, mixed.placements[..43]);
        assert_eq!(mixed.placements.len(), 156);
        assert_eq!(mixed.sun, original.sun);
        assert_eq!(mixed.water_surfaces, original.water_surfaces);
        assert_eq!(mixed.grass_patches, original.grass_patches);
        assert_eq!(mixed.terrain, original.terrain);
        let terrain = mixed.terrain.as_ref().unwrap();
        let base_by_id: std::collections::HashMap<_, _> = index
            .bases()
            .iter()
            .map(|base| (base.id.as_str(), base))
            .collect();
        let mut mask_count = 0;
        let mut blend_count = 0;
        let mut block_counts = [0; 9];
        for (index, (before, after)) in original
            .placements
            .iter()
            .zip(&mixed.placements)
            .enumerate()
        {
            let base = base_by_id[after.base.as_str()];
            if base.alpha.is_opaque() {
                assert_eq!(before, after);
                continue;
            }

            let prop_index = index
                .checked_sub(preset.textures as usize)
                .expect("landmarks stay opaque");
            let block = prop_index / 16;
            block_counts[block] += 1;
            assert_eq!(after.id, before.id);
            assert_eq!(after.pose.rotation, before.pose.rotation);
            let [x, y, z] = after.pose.translation;
            assert_eq!(
                [x, z],
                [before.pose.translation[0], before.pose.translation[2]]
            );
            let BaseGeometry::Primitive {
                primitive: Primitive::Box { size },
            } = &base.geometry
            else {
                panic!("alpha placement must use a box panel");
            };
            assert!(size[2] < 0.1);
            assert_eq!(
                y,
                terrain.surface_at([x, z]).unwrap().height + size[1] * 0.5
            );
            if (block + 1).is_multiple_of(8) {
                assert_eq!(base.alpha, BaseAlpha::Blend { opacity: 0.55 });
                assert_eq!(base.base_color_texture, None);
                blend_count += 1;
            } else {
                assert_eq!(base.alpha, BaseAlpha::Mask { cutoff: 0.5 });
                assert_eq!(
                    base.base_color_texture.as_deref(),
                    Some(lattice.id.as_str())
                );
                mask_count += 1;
            }
        }
        assert_eq!(block_counts, [1; 9]);
        assert_eq!((mask_count, blend_count), (8, 1));
    }

    #[test]
    fn smaller_corpus_is_a_stable_prefix_of_the_same_world() {
        let temp = tempfile::tempdir().unwrap();
        let low = temp.path().join("low");
        let high = temp.path().join("high");
        let preset = Preset {
            dimensions: [129, 81],
            textures: 12,
            texture_size: 16,
            placements: 30,
            ..Preset::default()
        };
        generate(&low, preset, None).unwrap();
        generate(
            &high,
            Preset {
                placements: 61,
                ..preset
            },
            None,
        )
        .unwrap();

        let read = |root: &Path, key: &str| fs::read(root.join("source").join(key)).unwrap();
        let index = generated_world(&low);
        assert_eq!(read(&low, WORLD_INDEX_KEY), read(&high, WORLD_INDEX_KEY));
        let low_scene = SpaceScene::from_bytes(&read(&low, SCENE_KEY)).unwrap();
        let high_scene = SpaceScene::from_bytes(&read(&high, SCENE_KEY)).unwrap();
        let space = index.space(WORLD).unwrap();
        index.check_scene(space, &low_scene).unwrap();
        index.check_scene(space, &high_scene).unwrap();
        assert_eq!(low_scene.terrain, high_scene.terrain);
        assert_eq!(low_scene.sun, high_scene.sun);
        assert_eq!(low_scene.grass_patches, high_scene.grass_patches);
        assert_eq!(low_scene.water_surfaces, high_scene.water_surfaces);
        assert_eq!(low_scene.placements.len(), 30);
        assert_eq!(high_scene.placements.len(), 61);
        assert_eq!(low_scene.placements, high_scene.placements[..30]);
        assert_eq!(index.meshes.len(), 2);

        let mut unique = std::collections::HashSet::new();
        for texture in &index.textures {
            let bytes = read(&low, &texture.key);
            let layout = texture.layout().unwrap();
            assert_eq!(bytes.len() as u64, layout.byte_len());
            assert_eq!(bytes, read(&high, &texture.key));
            assert!(bytes.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 255));
            assert!(unique.insert(bytes));
        }
    }
}
