//! Generate deterministic World V6 exterior data for renderer and streaming measurements.
//! Use the same options with `--placements 5000` and `--placements 200000` for a placement-count comparison.

use std::env;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::Path;

use glam::{Mat3, Quat, Vec3};
use mundus_vfs::{Mount, Vfs};
use mundus_world::{
    BaseGeometry, BaseObject, Bounds, GrassPatch, MeshAsset, Placement, Pose, Primitive, Space,
    SpawnPoint, Sun, Terrain, TerrainLayout, TerrainSample, TextureAsset, TextureLayout,
    WORLD_FORMAT_VERSION, WORLD_INDEX_KEY, WaterSurface, WorldIndex, WorldRepresentation,
};
use serde::ser::SerializeSeq;
use serde::{Serialize, Serializer};

const WORLD: &str = "exterior-stress";
const SCENE_KEY: &str = "world/exterior-stress/scene.json";
const PORTAL_LAB: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/portal-lab");
const MESHES: [&str; 2] = ["obelisk", "sculpture"];
const DENSE_CENTERS: [f32; 6] = [0.10, 0.26, 0.42, 0.58, 0.74, 0.90];
const DENSE_HALF_WIDTH: f32 = 0.032;
const LANDMARK_SIZE: [f32; 3] = [8.0, 14.0, 8.0];
const PROP_MARGIN: f32 = 7.0;
const Y_BOUNDS: [f32; 2] = [-96.0, 96.0];
const WATER_Y: f32 = -6.0;
const PATTERN_SIZE: u32 = 8;

const USAGE: &str = "streaming_stress_corpus <new-dir> [--seed N] [--width N] [--depth N]\n    [--spacing METERS] [--placements N] [--textures N] [--texture-size N]\n    Defaults: seed 7331, 1025×1025 samples, 2 m, 200000 placements, 96 textures at 512×512.\n    Write a loose authoring mount to <new-dir>/source. Texture size must be a power of two (at least 8).";

#[derive(Clone, Copy)]
struct Preset {
    seed: u64,
    dimensions: [u32; 2],
    spacing: f32,
    placements: u32,
    textures: u32,
    texture_size: u32,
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

#[derive(Clone, Copy)]
enum Prop {
    Landmark,
    Obelisk,
    Sculpture,
}

impl Prop {
    const ALL: [Self; 3] = [Self::Landmark, Self::Obelisk, Self::Sculpture];

    fn id(self, texture: u32) -> String {
        let name = match self {
            Self::Landmark => "landmark",
            Self::Obelisk => "obelisk",
            Self::Sculpture => "sculpture",
        };
        format!("{name}-{texture:06}")
    }

    fn geometry(self) -> BaseGeometry {
        match self {
            Self::Landmark => BaseGeometry::Primitive {
                primitive: Primitive::Box {
                    size: LANDMARK_SIZE,
                },
            },
            Self::Obelisk => BaseGeometry::Mesh {
                mesh: MESHES[0].into(),
            },
            Self::Sculpture => BaseGeometry::Mesh {
                mesh: MESHES[1].into(),
            },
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

struct Placements<'a> {
    exterior: &'a Exterior,
    terrain: &'a Terrain,
    mesh_offsets: [f32; 2],
}

impl Placements<'_> {
    fn placement(&self, index: u32) -> Option<Placement> {
        let scene = self.exterior;
        let [width, depth] = scene.extent;
        let textures = scene.preset.textures;
        let key = mix(scene.preset.seed.wrapping_add(u64::from(index)));
        let x_roll = unit(key);
        let z_roll = unit(mix(key ^ 0x5828_35c5_0425_a66b));
        let zones = DENSE_CENTERS.len() as u64;
        let (prop, texture, x, z) = if index < textures {
            let zone = (u64::from(index) * zones / u64::from(textures)) as usize;
            let center = DENSE_CENTERS[zone];
            (
                Prop::Landmark,
                index,
                width * (center + (2.0 * x_roll - 1.0) * DENSE_HALF_WIDTH),
                scene.route_z + (2.0 * z_roll - 1.0) * 43.0_f32.min(depth * 0.18),
            )
        } else {
            let mesh_index = index - textures;
            let prop = if mesh_index.is_multiple_of(4) {
                Prop::Sculpture
            } else {
                Prop::Obelisk
            };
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
            (prop, texture, x, z)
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
        let y = self.terrain.surface_at([x, z])?.height + prop.ground_offset(self.mesh_offsets);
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
            base: prop.id(texture),
            marker: None,
            origin: None,
        })
    }
}

impl Serialize for Placements<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let count = self.exterior.preset.placements;
        let mut sequence = serializer.serialize_seq(Some(count as usize))?;
        for index in 0..count {
            let placement = self.placement(index).ok_or_else(|| {
                serde::ser::Error::custom(format!("prop-{index:010} missed the terrain"))
            })?;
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

fn generate(root: &Path, preset: Preset) -> Result<(), Box<dyn Error>> {
    let exterior = Exterior::new(preset)?;
    let texture_bytes = TextureLayout::new(preset.texture_size, preset.texture_size)
        .and_then(|layout| layout.byte_len().checked_mul(u64::from(preset.textures)))
        .ok_or("unique texture byte total overflows")?;
    let (library, templates) = load_mesh_templates()?;
    let mesh_offsets = templates.each_ref().map(|mesh| -mesh.bounds.min[1]);
    let meshes = templates.each_ref().map(|template| {
        let mut mesh = template.clone();
        mesh.key = format!("world/{WORLD}/meshes/{}.mesh", mesh.id);
        mesh
    });
    let mesh_bytes: u64 = meshes.iter().map(|mesh| mesh.byte_len().unwrap()).sum();
    let textures: Vec<_> = (0..preset.textures)
        .map(|slot| texture_asset(slot, preset.texture_size))
        .collect();
    let base_objects = textures
        .iter()
        .enumerate()
        .flat_map(|(slot, texture)| {
            Prop::ALL.map(|prop| BaseObject {
                id: prop.id(slot as u32),
                geometry: prop.geometry(),
                color: [1.0; 3],
                alpha: Default::default(),
                base_color_texture: Some(texture.id.clone()),
                origin: None,
            })
        })
        .collect();
    let index = WorldIndex {
        version: WORLD_FORMAT_VERSION,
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
        base_objects,
        meshes: Vec::from(meshes),
    };
    WorldIndex::from_bytes(&serde_json::to_vec(&index)?)?;

    fs::create_dir(root)?;
    let source = root.join("source");
    for (template, mesh) in templates.iter().zip(&index.meshes) {
        let mut payload = create_record(&source, &mesh.key)?;
        library.copy_exact_to(&template.key, mesh.byte_len().unwrap(), &mut payload)?;
        payload.flush()?;
    }
    for (slot, texture) in index.textures.iter().enumerate() {
        let mut writer = create_record(&source, &texture.key)?;
        write_texture(
            &mut writer,
            texture.width,
            &paint_pattern(preset.seed, slot as u32),
        )?;
        writer.flush()?;
    }

    let terrain = exterior.terrain()?;
    let scene = ExteriorScene {
        version: WORLD_FORMAT_VERSION,
        space: WORLD,
        terrain: &terrain,
        placements: Placements {
            exterior: &exterior,
            terrain: &terrain,
            mesh_offsets,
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
    write_record(&source, WORLD_INDEX_KEY, &index)?;

    let landmarks = preset.placements.min(preset.textures);
    let props = preset.placements - landmarks;
    let sculptures = props.div_ceil(4);
    let obelisks = props - sculptures;
    let scene_bytes = fs::metadata(source.join(SCENE_KEY))?.len();
    println!(
        "world={WORLD} terrain={:?} spacing={} seed={} scene_bytes={scene_bytes}\n         placements={} landmarks={landmarks} obelisk_instances={obelisks} sculpture_instances={sculptures} unique_meshes={} mesh_bytes={mesh_bytes}\n         unique_textures={} texture_size={} texture_bytes={texture_bytes} grass_patches={} water_surfaces=1",
        preset.dimensions,
        preset.spacing,
        preset.seed,
        preset.placements,
        index.meshes.len(),
        preset.textures,
        preset.texture_size,
        scene.grass_patches.len(),
    );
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
    while let Some(flag) = args.next() {
        let value = args
            .next()
            .ok_or_else(|| format!("{flag:?} requires a value"))?;
        let value = value.to_str().ok_or("option values must be UTF-8")?;
        match flag.to_str() {
            Some("--seed") => preset.seed = value.parse()?,
            Some("--width") => preset.dimensions[0] = value.parse()?,
            Some("--depth") => preset.dimensions[1] = value.parse()?,
            Some("--spacing") => preset.spacing = value.parse()?,
            Some("--placements") => preset.placements = value.parse()?,
            Some("--textures") => preset.textures = value.parse()?,
            Some("--texture-size") => preset.texture_size = value.parse()?,
            _ => return Err(format!("unknown option {flag:?}\n{USAGE}").into()),
        }
    }
    generate(Path::new(&root), preset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mundus_world::SpaceScene;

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
        generate(&low, preset).unwrap();
        generate(
            &high,
            Preset {
                placements: 61,
                ..preset
            },
        )
        .unwrap();

        let read = |root: &Path, key: &str| fs::read(root.join("source").join(key)).unwrap();
        let index = WorldIndex::from_bytes(&read(&low, WORLD_INDEX_KEY)).unwrap();
        assert_eq!(read(&low, WORLD_INDEX_KEY), read(&high, WORLD_INDEX_KEY));
        let low_scene = SpaceScene::from_bytes(&read(&low, SCENE_KEY)).unwrap();
        let high_scene = SpaceScene::from_bytes(&read(&high, SCENE_KEY)).unwrap();
        index.check_scene(&low_scene).unwrap();
        index.check_scene(&high_scene).unwrap();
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
            let layout = TextureLayout::new(texture.width, texture.height).unwrap();
            assert_eq!(bytes.len() as u64, layout.byte_len());
            assert_eq!(bytes, read(&high, &texture.key));
            assert!(bytes.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 255));
            assert!(unique.insert(bytes));
        }
    }
}
