//! Build the Coastal Highlands authoring source by converting the staged DCC assets with mundus-cook.
//! Run coastal_highlands --assets <dcc> --cooker <mundus-cook-exe> --output <new-authoring-dir>.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use glam::{Mat3, Quat, Vec3};
use mundus_world::{
    BaseAlpha, BaseGeometry, BaseObject, Bounds, GrassPatch, MeshAsset, Placement, Pose, Space,
    SpaceScene, SpawnPoint, Sun, Terrain, TerrainLayout, TerrainSample, TextureAsset,
    TextureLayout, WORLD_FORMAT_VERSION, WORLD_INDEX_KEY, WaterSurface, WorldIndex,
    WorldRepresentation,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

const WORLD: &str = "coastal-highlands";
const SCENE: &str = "world/coastal-highlands/scene.json";
const ASSET_PREFIX: &str = "assets/coastal-highlands";
const WIDTH: f32 = 1536.0;
const DEPTH: f32 = 1024.0;
const LAYOUT: TerrainLayout = TerrainLayout {
    origin: [0.0, 0.0],
    spacing: 2.0,
    dimensions: [769, 513],
};
const SPACE_BOUNDS: Bounds = Bounds {
    min: [-5000.0, -48.0, 0.0],
    max: [6536.0, 184.0, 6024.0],
};
const HERO: [f32; 2] = [318.0, 460.0];
const COAST_VIEW: [f32; 2] = [1280.0, 655.0];
const SEED: u64 = 0xac67_cf36_246a_aa61;

const MEADOW: u16 = 0;
const DRY_GRASS: u16 = 1;
const STONE: u16 = 2;
const FOREST_FLOOR: u16 = 3;
const SAND: u16 = 4;

// Each ellipse is a position, radii in XZ, and density at the centre.
const GROVES: [([f32; 2], [f32; 2], f32); 10] = [
    ([170.0, 195.0], [130.0, 110.0], 0.95),
    ([420.0, 245.0], [180.0, 106.0], 0.94),
    ([630.0, 380.0], [135.0, 113.0], 0.98),
    ([260.0, 660.0], [155.0, 96.0], 0.86),
    ([570.0, 710.0], [156.0, 90.0], 0.90),
    ([820.0, 180.0], [161.0, 126.0], 0.95),
    ([997.0, 300.0], [162.0, 115.0], 0.93),
    ([1130.0, 625.0], [137.0, 95.0], 0.96),
    ([1400.0, 405.0], [123.0, 130.0], 0.93),
    ([1430.0, 650.0], [96.0, 91.0], 0.88),
];
const CLEARINGS: [([f32; 2], [f32; 2]); 4] = [
    ([380.0, 465.0], [177.0, 78.0]),
    ([715.0, 570.0], [115.0, 90.0]),
    ([1050.0, 487.0], [116.0, 59.0]),
    (COAST_VIEW, [73.0, 49.0]),
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AssetSet {
    version: u32,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Asset {
    id: String,
    role: Role,
    variant: String,
    source: PathBuf,
    texture: PathBuf,
    alpha_cutoff: Option<f32>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Role {
    TreeTrunk,
    TreeFoliage,
    Shrub,
    Rock,
}

struct Vegetation<'a> {
    trees: Vec<(&'a Asset, &'a Asset)>,
    shrubs: Vec<&'a Asset>,
    rocks: Vec<&'a Asset>,
    ledge: &'a Asset,
}

struct SceneAssets {
    meshes: Vec<MeshAsset>,
    textures: Vec<TextureAsset>,
    bases: Vec<BaseObject>,
}

fn read_record<T: DeserializeOwned>(path: &Path) -> Result<T, Box<dyn Error>> {
    let file =
        File::open(path).map_err(|err| io::Error::other(format!("{}: {err}", path.display())))?;
    serde_json::from_reader(BufReader::new(file))
        .map_err(|err| io::Error::other(format!("{}: {err}", path.display())).into())
}

fn write_record(root: &Path, key: &str, value: &impl Serialize) -> Result<(), Box<dyn Error>> {
    let path = root.join(key);
    fs::create_dir_all(path.parent().expect("world record keys have parents"))?;
    let mut writer = BufWriter::new(File::create_new(path)?);
    serde_json::to_writer(&mut writer, value)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

fn valid_id(id: &str) -> bool {
    let alphanumeric = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    let mut bytes = id.bytes();
    bytes.next().is_some_and(alphanumeric)
        && bytes.all(|byte| alphanumeric(byte) || matches!(byte, b'-' | b'_'))
}

fn assembly(assets: &[Asset]) -> Result<Vegetation<'_>, Box<dyn Error>> {
    let mut ids = BTreeSet::new();
    let mut trunks = BTreeMap::new();
    let mut foliage = BTreeMap::new();
    let mut shrubs = Vec::new();
    let mut rocks = Vec::new();
    let mut ledge = None;
    for asset in assets {
        if !valid_id(&asset.id) || !valid_id(&asset.variant) || !ids.insert(&asset.id) {
            return Err(format!("invalid or repeated asset ID or variant: {}", asset.id).into());
        }
        let cutout = matches!(asset.role, Role::TreeFoliage | Role::Shrub);
        if cutout != asset.alpha_cutoff.is_some()
            || asset.alpha_cutoff.is_some_and(|a| !(0.0..1.0).contains(&a))
        {
            return Err(format!("incorrect alpha cutoff for {}", asset.id).into());
        }
        let duplicate = match asset.role {
            Role::TreeTrunk => trunks.insert(asset.variant.as_str(), asset).is_some(),
            Role::TreeFoliage => foliage.insert(asset.variant.as_str(), asset).is_some(),
            Role::Shrub => {
                shrubs.push(asset);
                false
            }
            Role::Rock if asset.variant == "scarp-ledge" => ledge.replace(asset).is_some(),
            Role::Rock => {
                rocks.push(asset);
                false
            }
        };
        if duplicate {
            return Err(
                format!("multiple assets for the role of variant {}", asset.variant).into(),
            );
        }
    }
    if trunks.is_empty()
        || !trunks.keys().eq(foliage.keys())
        || shrubs.is_empty()
        || rocks.is_empty()
    {
        return Err("asset set needs paired tree parts, shrubs and rocks".into());
    }
    let trees = trunks
        .into_iter()
        .map(|(variant, trunk)| (trunk, foliage[variant]))
        .collect();
    Ok(Vegetation {
        trees,
        shrubs,
        rocks,
        ledge: ledge.ok_or("asset set is missing the scarp-ledge rock")?,
    })
}

fn source_file(root: &Path, relative: &Path) -> Result<PathBuf, Box<dyn Error>> {
    if relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|p| matches!(p, Component::Normal(_)))
    {
        return Err(format!("asset path must be relative: {}", relative.display()).into());
    }
    let file = root.join(relative).canonicalize()?;
    if !file.starts_with(root) || !file.is_file() {
        return Err(format!(
            "asset path leaves the staging directory: {}",
            relative.display()
        )
        .into());
    }
    Ok(file)
}

fn png_dimensions(file: &Path) -> Result<(u32, u32), Box<dyn Error>> {
    let mut head = [0; 24];
    File::open(file)?.read_exact(&mut head)?;
    if &head[..16] != b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR" {
        return Err(format!("expected a PNG with an IHDR header: {}", file.display()).into());
    }
    let width = u32::from_be_bytes(head[16..20].try_into()?);
    let height = u32::from_be_bytes(head[20..24].try_into()?);
    Ok((width, height))
}

fn run_converter(cooker: &Path, kind: &str, from: &Path, to: &Path) -> Result<(), Box<dyn Error>> {
    let status = Command::new(cooker).arg(kind).arg(from).arg(to).status()?;
    if !status.success() {
        return Err(format!(
            "mundus-cook {kind} failed for {} with {status}",
            from.display()
        )
        .into());
    }
    Ok(())
}

fn convert_assets(
    cooker: &Path,
    source: &Path,
    out: &Path,
    scratch: &Path,
    assets: &[Asset],
) -> Result<SceneAssets, Box<dyn Error>> {
    let mut catalog = SceneAssets {
        meshes: Vec::with_capacity(assets.len()),
        textures: Vec::with_capacity(assets.len()),
        bases: Vec::with_capacity(assets.len()),
    };
    for asset in assets {
        let mesh_source = source_file(source, &asset.source)?;
        let texture_source = source_file(source, &asset.texture)?;
        let product = scratch.join(&asset.id);
        run_converter(cooker, "mesh", &mesh_source, &product)?;
        let mesh: MeshAsset = read_record(&product.join("mesh.json"))?;
        let wanted = format!("{ASSET_PREFIX}/{}.mesh", asset.id);
        mesh.validate()?;
        if mesh.id != asset.id || mesh.key != wanted || mesh.skin.is_some() || mesh.lods.len() != 3
        {
            return Err(format!(
                "{} needs its own static mesh and two authored LODs",
                asset.id
            )
            .into());
        }
        let mesh_destination = out.join(&mesh.key);
        fs::create_dir_all(mesh_destination.parent().expect("mesh keys have parents"))?;
        let bytes = fs::copy(product.join("payload").join(&mesh.key), &mesh_destination)?;
        if Some(bytes) != mesh.byte_len() {
            return Err(format!("mesh payload and descriptor disagree: {}", asset.id).into());
        }

        let (width, height) = png_dimensions(&texture_source)?;
        let layout = TextureLayout::new(width, height).ok_or("invalid texture dimensions")?;
        let key = format!("{ASSET_PREFIX}/{}.rgba8", asset.id);
        let texture_destination = out.join(&key);
        run_converter(cooker, "texture", &texture_source, &texture_destination)?;
        if fs::metadata(texture_destination)?.len() != layout.byte_len() {
            return Err(
                format!("texture payload and PNG dimensions disagree: {}", asset.id).into(),
            );
        }
        catalog.textures.push(TextureAsset {
            id: asset.id.clone(),
            key,
            width,
            height,
        });
        catalog.bases.push(BaseObject {
            id: asset.id.clone(),
            geometry: BaseGeometry::Mesh {
                mesh: mesh.id.clone(),
            },
            color: [1.0; 3],
            alpha: asset
                .alpha_cutoff
                .map_or_else(BaseAlpha::default, |cutoff| BaseAlpha::Mask { cutoff }),
            base_color_texture: Some(asset.id.clone()),
            origin: None,
        });
        catalog.meshes.push(mesh);
    }
    Ok(catalog)
}

fn hash(mut value: u64) -> u64 {
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

fn unit(seed: u64) -> f32 {
    (hash(seed) >> 40) as f32 * (1.0 / (1 << 24) as f32)
}

fn smoothstep(low: f32, high: f32, value: f32) -> f32 {
    let t = ((value - low) / (high - low)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn blend(a: f32, b: f32, weight: f32) -> f32 {
    a + (b - a) * weight
}

fn noise([x, z]: [f32; 2], spacing: f32, seed: u64) -> f32 {
    let (x, z) = (x / spacing, z / spacing);
    let (ix, iz) = (x.floor() as i64, z.floor() as i64);
    let tx = smoothstep(0.0, 1.0, x - x.floor());
    let tz = smoothstep(0.0, 1.0, z - z.floor());
    let node = |i: i64, j: i64| {
        unit(seed ^ (i as u64).wrapping_mul(0xad78_21df) ^ (j as u64).rotate_left(32)) * 2.0 - 1.0
    };
    blend(
        blend(node(ix, iz), node(ix + 1, iz), tx),
        blend(node(ix, iz + 1), node(ix + 1, iz + 1), tx),
        tz,
    )
}

fn ellipse([x, z]: [f32; 2], [cx, cz]: [f32; 2], [rx, rz]: [f32; 2]) -> f32 {
    ((x - cx) / rx).powi(2) + ((z - cz) / rz).powi(2)
}

fn hill(point: [f32; 2], position: [f32; 2], radius: [f32; 2]) -> f32 {
    (-ellipse(point, position, radius)).exp()
}

fn shoreline(x: f32) -> f32 {
    786.0
        + 54.0 * (x / 234.0 + 0.55).sin()
        + 24.0 * (x / 86.0 + 1.2).sin()
        + 12.0 * (x / 49.0).sin()
}

fn scarp_x(z: f32) -> f32 {
    856.0 + (z - 504.0) * 0.18 + 20.0 * (z / 82.0).sin()
}

fn height(point @ [x, z]: [f32; 2]) -> f32 {
    let inland = shoreline(x) - z;
    let shore = (inland * 0.18).clamp(-36.0, 20.0);
    if inland <= 0.0 {
        return shore;
    }
    let shoulders = 25.0 * hill(point, [348.0, 339.0], [215.0, 142.0])
        + 32.0 * hill(point, [594.0, 408.0], [253.0, 175.0])
        + 43.0 * hill(point, [1087.0, 476.0], [263.0, 211.0])
        + 37.0 * hill(point, [1302.0, 271.0], [204.0, 191.0])
        + 30.0 * hill(point, [1442.0, 590.0], [165.0, 130.0]);
    let rim =
        34.0 * smoothstep(
            -13.0,
            15.0,
            x - scarp_x(z) + 5.0 * noise(point, 45.0, SEED ^ 23),
        ) * hill(point, [1028.0, 505.0], [290.0, 181.0]);
    let upland = 26.0
        + shoulders
        + rim
        + 10.0 * noise(point, 178.0, SEED)
        + 4.6 * noise(point, 69.0, SEED ^ 7)
        + 1.2 * noise(point, 21.0, SEED ^ 17);
    blend(shore, upland, smoothstep(15.0, 158.0, inland))
}

fn glade(point: [f32; 2]) -> f32 {
    CLEARINGS
        .into_iter()
        .fold(1.0_f32, |open, (center, radii)| {
            open.min(smoothstep(0.70, 1.47, ellipse(point, center, radii)))
        })
}

fn grove(point: [f32; 2]) -> f32 {
    let strength = GROVES
        .into_iter()
        .fold(0.0_f32, |max, (center, radii, strength)| {
            max.max(strength * (1.0 - smoothstep(0.24, 1.45, ellipse(point, center, radii))))
        });
    let variation =
        0.83 + 0.23 * noise(point, 31.0, SEED ^ 59) + 0.10 * noise(point, 14.0, SEED ^ 67);
    strength * variation * glade(point)
}

fn terrain() -> Terrain {
    let [width, depth] = LAYOUT.dimensions.map(|n| n as usize);
    let point = |x: usize, z: usize| [x as f32 * LAYOUT.spacing, z as f32 * LAYOUT.spacing];
    let mut samples = Vec::with_capacity(width * depth);
    for z in 0..depth {
        for x in 0..width {
            samples.push(TerrainSample {
                height: height(point(x, z)),
                material: MEADOW,
            });
        }
    }
    for z in 0..depth {
        for x in 0..width {
            let (left, right) = (x.saturating_sub(1), (x + 1).min(width - 1));
            let (back, front) = (z.saturating_sub(1), (z + 1).min(depth - 1));
            let a = samples[z * width + right].height - samples[z * width + left].height;
            let b = samples[front * width + x].height - samples[back * width + x].height;
            let slope = (a / ((right - left) as f32 * LAYOUT.spacing))
                .hypot(b / ((front - back) as f32 * LAYOUT.spacing));
            let sample = &mut samples[z * width + x];
            let point = point(x, z);
            let dryness = noise(point, 83.0, SEED ^ 31) + 0.36 * noise(point, 26.0, SEED ^ 33);
            sample.material = if sample.height <= 4.8 {
                SAND
            } else if slope > 0.60 + dryness * 0.12 {
                STONE
            } else if grove(point) > 0.53 {
                FOREST_FLOOR
            } else if dryness > 0.35 || (sample.height < 14.0 && dryness > -0.18) {
                DRY_GRASS
            } else {
                MEADOW
            };
        }
    }
    Terrain {
        origin: LAYOUT.origin,
        spacing: LAYOUT.spacing,
        dimensions: LAYOUT.dimensions,
        samples,
    }
}

fn scatter(spacing: f32, seed: u64, mut emit: impl FnMut([f32; 2], u64)) {
    let cols = (WIDTH / spacing) as u32;
    let rows = (DEPTH / spacing) as u32;
    for z in 0..rows {
        for x in 0..cols {
            let cell = hash(seed ^ (u64::from(z) << 32) ^ u64::from(x));
            let sample = |i| spacing * (0.14 + unit(cell ^ i) * 0.72);
            let point = [
                x as f32 * spacing + sample(11),
                z as f32 * spacing + sample(19),
            ];
            if point[0] >= 25.0 && point[0] <= WIDTH - 25.0 && point[1] >= 25.0 {
                emit(point, cell);
            }
        }
    }
}

fn pick(variants: &[&Asset], seed: u64) -> String {
    variants[(hash(seed) % variants.len() as u64) as usize]
        .id
        .clone()
}

fn placement(id: String, base: String, point: [f32; 2], y: f32, yaw: f32) -> Placement {
    Placement {
        id,
        base,
        pose: Pose {
            translation: [point[0], y, point[1]],
            rotation: Quat::from_rotation_y(yaw).to_array(),
        },
        marker: None,
        origin: None,
    }
}

fn placements(terrain: &Terrain, veg: &Vegetation<'_>) -> Vec<Placement> {
    let mut items = Vec::new();
    let mut trees = 0;
    scatter(6.6, SEED ^ 0x13, |point, seed| {
        let density = grove(point);
        let surface = terrain
            .surface_at(point)
            .expect("scatter stays within terrain");
        if surface.height < 9.0 || surface.material == STONE || unit(seed ^ 61) >= density * 0.87 {
            return;
        }
        let [_, z] = point;
        if (z - 528.0).abs() < 20.0 && surface.height > 105.0 {
            return;
        }
        let (trunk, crown) = veg.trees[(hash(seed ^ 313) % veg.trees.len() as u64) as usize];
        let yaw = unit(seed ^ 103) * std::f32::consts::TAU;
        let root = surface.height - 0.15;
        items.push(placement(
            format!("tree-{trees:05}-trunk"),
            trunk.id.clone(),
            point,
            root,
            yaw,
        ));
        items.push(placement(
            format!("tree-{trees:05}-crown"),
            crown.id.clone(),
            point,
            root,
            yaw,
        ));
        trees += 1;
    });

    let mut shrubs = 0;
    scatter(4.9, SEED ^ 0x61, |point, seed| {
        let surface = terrain
            .surface_at(point)
            .expect("scatter stays within terrain");
        let density = grove(point);
        let threshold = (0.012 + 0.055 * (1.0 - (density - 0.40).abs() * 2.3).max(0.0))
            * smoothstep(0.18, 0.56, 0.42 + noise(point, 47.0, SEED ^ 191) * 0.37);
        if surface.height < 5.5 || surface.material == STONE || unit(seed ^ 451) >= threshold {
            return;
        }
        items.push(placement(
            format!("shrub-{shrubs:05}"),
            pick(&veg.shrubs, seed ^ 103),
            point,
            surface.height - 0.14,
            unit(seed ^ 301) * std::f32::consts::TAU,
        ));
        shrubs += 1;
    });

    let mut rocks = 0;
    scatter(10.2, SEED ^ 0xa0, |point @ [x, z], seed| {
        let surface = terrain
            .surface_at(point)
            .expect("scatter stays within terrain");
        let along_face = hill(point, [scarp_x(z) - 25.0, 530.0], [93.0, 163.0]);
        let broken_ground = smoothstep(0.21, 0.70, noise(point, 42.0, SEED ^ 97));
        let threshold = 0.007 + 0.51 * along_face + 0.21 * broken_ground;
        if surface.height < 4.0 || x > WIDTH - 28.0 || unit(seed ^ 513) >= threshold {
            return;
        }
        items.push(placement(
            format!("rock-{rocks:05}"),
            pick(&veg.rocks, seed ^ 104),
            point,
            surface.height - 0.52,
            unit(seed ^ 301) * std::f32::consts::TAU,
        ));
        rocks += 1;
    });

    for (index, (z, shift, yaw)) in [
        (404.0, -5.0, 1.44),
        (464.0, 2.0, 1.22),
        (524.0, 1.0, 1.60),
        (582.0, 4.0, 1.80),
        (635.0, -6.0, 1.15),
    ]
    .into_iter()
    .enumerate()
    {
        let point = [scarp_x(z) + shift, z];
        let y = terrain
            .surface_at(point)
            .expect("rock face is inside terrain")
            .height
            - 5.8;
        items.push(placement(
            format!("scarp-{index:02}"),
            veg.ledge.id.clone(),
            point,
            y,
            yaw,
        ));
    }
    items
}

fn grass(terrain: &Terrain) -> Vec<GrassPatch> {
    let mut patches = Vec::new();
    for coord @ [x, z] in LAYOUT.pages() {
        let [min, max] = LAYOUT
            .page_bounds(coord)
            .expect("enumerated terrain pages exist");
        let center = [f32::midpoint(min[0], max[0]), f32::midpoint(min[1], max[1])];
        let candidates = [min, max, [min[0], max[1]], [max[0], min[1]], center];
        if !candidates.into_iter().any(|p| {
            terrain
                .surface_at(p)
                .is_some_and(|s| matches!(s.material, MEADOW | DRY_GRASS))
        }) {
            continue;
        }
        let lush = (0.52 + 0.45 * noise(center, 84.0, SEED ^ 93)).clamp(0.0, 1.0);
        let foreground = hill(center, [377.0, 470.0], [123.0, 83.0]);
        let clearing = 1.0 - glade(center);
        let density = (2.5 + 7.0 * lush + 9.0 * clearing + 16.0 * foreground).min(30.0);
        patches.push(GrassPatch {
            id: format!("grass-{x:02}-{z:02}"),
            min,
            max,
            density,
            seed: hash(SEED ^ 0x9632 ^ (u64::from(z) << 32) ^ u64::from(x)),
            blade_height: [0.17 + lush * 0.13, 0.46 + lush * 0.36],
            blade_width: 0.030 + lush * 0.012,
            color: [0.32 - 0.10 * lush, 0.42 + 0.15 * lush, 0.18 - 0.055 * lush],
            terrain_materials: vec![MEADOW, DRY_GRASS],
        });
    }
    patches
}

fn water() -> WaterSurface {
    let [left, _, _] = SPACE_BOUNDS.min;
    let [right, _, far] = SPACE_BOUNDS.max;
    let near = 684.0;
    WaterSurface {
        id: "coastal-ocean".into(),
        vertices: vec![
            [left, 0.0, near],
            [right, 0.0, near],
            [right, 0.0, far],
            [left, 0.0, far],
        ],
        triangles: vec![[0, 2, 1], [0, 3, 2]],
        color: [0.10, 0.32, 0.43],
        opacity: 0.76,
        flow: [-0.043, 0.074],
        wave_scale: 4.5,
    }
}

fn viewpoint(terrain: &Terrain, [x, z]: [f32; 2], target: [f32; 3]) -> Pose {
    let ground = terrain
        .surface_at([x, z])
        .expect("viewpoint is inside the terrain");
    let eye = Vec3::new(x, ground.height + 1.73, z);
    let forward = (Vec3::from_array(target) - eye).normalize();
    let right = forward.cross(Vec3::Y).normalize();
    Pose {
        translation: eye.to_array(),
        rotation: Quat::from_mat3(&Mat3::from_cols(right, right.cross(forward), -forward))
            .to_array(),
    }
}

fn ready_destination(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("authoring output exists: {}", path.display()),
        )),
    }
}

fn generate(assets_folder: &Path, cooker: &Path, output: &Path) -> Result<(), Box<dyn Error>> {
    ready_destination(output)?;
    let assets_folder = assets_folder.canonicalize()?;
    let cooker = cooker.canonicalize()?;
    let mut asset_set: AssetSet = read_record(&assets_folder.join("asset_set.json"))?;
    if asset_set.version != 1 {
        return Err(format!("unsupported asset set version {}", asset_set.version).into());
    }
    asset_set.assets.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    let vegetation = assembly(&asset_set.assets)?;

    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let stage = tempfile::Builder::new()
        .prefix(".coastal-highlands-")
        .tempdir_in(parent)?;
    let products = tempfile::Builder::new()
        .prefix(".coastal-assets-")
        .tempdir_in(parent)?;
    let assets = convert_assets(
        &cooker,
        &assets_folder,
        stage.path(),
        products.path(),
        &asset_set.assets,
    )?;
    let terrain = terrain();
    let spawn = viewpoint(&terrain, HERO, [874.0, 92.0, 523.0]);
    let coast = viewpoint(&terrain, COAST_VIEW, [1448.0, 5.0, 929.0]);
    let index = WorldIndex {
        version: WORLD_FORMAT_VERSION,
        representation: WorldRepresentation::Authoring,
        id: WORLD.into(),
        spawn: SpawnPoint {
            space: WORLD.into(),
            pose: spawn,
        },
        spaces: vec![Space {
            id: WORLD.into(),
            scene: SCENE.into(),
            bounds: SPACE_BOUNDS,
        }],
        portals: Vec::new(),
        textures: assets.textures,
        base_objects: assets.bases,
        meshes: assets.meshes,
    };
    let scene = SpaceScene {
        version: WORLD_FORMAT_VERSION,
        space: WORLD.into(),
        placements: placements(&terrain, &vegetation),
        grass_patches: grass(&terrain),
        terrain: Some(terrain),
        terrain_pages: None,
        sun: Some(Sun {
            direction: [0.56, -0.81, 0.20],
            color: [1.0; 3],
            illuminance: 130_000.0,
            shadows: true,
            shadow_distance: 400.0,
        }),
        water_surfaces: vec![water()],
    };
    write_record(stage.path(), WORLD_INDEX_KEY, &index)?;
    write_record(stage.path(), SCENE, &scene)?;
    let validated_index = WorldIndex::from_bytes(&fs::read(stage.path().join(WORLD_INDEX_KEY))?)?;
    let validated_scene = SpaceScene::from_bytes(&fs::read(stage.path().join(SCENE))?)?;
    validated_index.check_scene(&validated_scene)?;
    ready_destination(output)?;
    fs::rename(stage.path(), output)?;

    let trees = scene
        .placements
        .iter()
        .filter(|p| p.id.starts_with("tree-") && p.id.ends_with("-trunk"))
        .count();
    println!(
        "Coastal Highlands V7: {trees} tree pairs, {} placements, {} grass pages",
        scene.placements.len(),
        scene.grass_patches.len()
    );
    println!("Hero spawn: {}", serde_json::to_string(&spawn)?);
    println!("Coastal viewpoint: {}", serde_json::to_string(&coast)?);
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [
        assets_flag,
        assets,
        cooker_flag,
        cooker,
        output_flag,
        output,
    ] = args.as_slice()
    else {
        return Err("usage: coastal_highlands --assets <dcc> --cooker <mundus-cook-exe> --output <new-authoring-dir>".into());
    };
    if assets_flag != "--assets" || cooker_flag != "--cooker" || output_flag != "--output" {
        return Err("usage: coastal_highlands --assets <dcc> --cooker <mundus-cook-exe> --output <new-authoring-dir>".into());
    }
    generate(Path::new(assets), Path::new(cooker), Path::new(output))
}
