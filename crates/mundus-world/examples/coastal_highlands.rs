//! Build the Coastal Highlands authoring source by converting the staged DCC assets with mundus-cook.
//! Run coastal_highlands --assets <dcc> --cooker <mundus-cook-exe> --output <new-authoring-dir>.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::env;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use glam::{Mat3, Quat, Vec2, Vec3};
use mundus_vfs::{Mount, Vfs, publish};
use mundus_world::{
    BaseAlpha, Bounds, GrassPatch, LodCategories, MeshAsset, NativeWorld, PackedPlacementStartup,
    Placement, Pose, RecordBase, Space, SpaceScene, SpawnPoint, Sun, Terrain, TerrainLayout,
    TerrainSample, TextureAsset, TextureLayout, WORLD_FORMAT_VERSION, WORLD_INDEX_FORMAT_VERSION,
    WORLD_INDEX_KEY, WaterSurface, WorldIndex, WorldRepresentation,
    records_native::authoring::{
        AuthoredGeometry, AuthoredMaterial, NativeAuthoring, open_generated_catalog,
    },
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

const WORLD: &str = "coastal-highlands";
const PACKAGE: &str = "mundus.generated.coastal-highlands";
const SCENE: &str = "world/coastal-highlands/scene.json";
const LOD_CATEGORIES: &[u8] =
    include_bytes!("../../../data/coastal-lod-categories/lod-categories/coastal-highlands.json");
const PACKED_PLACEMENT_STARTUP: &[u8] =
    include_bytes!("../../../data/coastal-packed-placements/settings/packed-placements.json");
const FOREST_SETTINGS: [(&str, &[u8]); 5] = [
    (
        "settings/forest-node-packets.json",
        include_bytes!("../../../data/coastal-forest/settings/forest-node-packets.json"),
    ),
    (
        "settings/forest-tiers.json",
        include_bytes!("../../../data/coastal-forest/settings/forest-tiers.json"),
    ),
    (
        "settings/forest-spatial-bands.json",
        include_bytes!("../../../data/coastal-forest-tiers/settings/forest-spatial-bands.json"),
    ),
    (
        "settings/forest-far-lods.json",
        include_bytes!("../../../data/coastal-forest-lods/settings/forest-far-lods.json"),
    ),
    (
        mundus_world::hlod::forest_canopy::FOREST_CANOPY_RECIPE_KEY,
        include_bytes!("../../../data/coastal-forest-canopy/settings/forest-canopy.json"),
    ),
];
const ASSET_PREFIX: &str = "assets/coastal-highlands";
const WIDTH: f32 = 10_240.0;
const DEPTH: f32 = 10_240.0;
const ROUTE_Z: f32 = 5_152.0;
const OCEAN_PADDING: f32 = 30_000.0;
const LAYOUT: TerrainLayout = TerrainLayout {
    origin: [0.0, 0.0],
    spacing: 4.0,
    dimensions: [2561, 2561],
};
const SPACE_BOUNDS: Bounds = Bounds {
    min: [-OCEAN_PADDING, -240.0, -OCEAN_PADDING],
    max: [WIDTH + OCEAN_PADDING, 2080.0, DEPTH + OCEAN_PADDING],
};
const HERO: [f32; 2] = [2208.0, 5738.0];
const COAST_VIEW: [f32; 2] = [640.0, 5600.0];
const PASS_VIEW: [f32; 2] = [5380.0, 3990.0];
const SEED: u64 = 0xac67_cf36_246a_aa61;
const TREE_COUNT: usize = 235_000;

const MEADOW: u16 = 0;
const DRY_GRASS: u16 = 1;
const STONE: u16 = 2;
const FOREST_FLOOR: u16 = 3;
const SAND: u16 = 4;
const ALPINE: u16 = 5;
const SNOW: u16 = 6;
const GRASS_MATERIALS: [u16; 4] = [MEADOW, DRY_GRASS, FOREST_FLOOR, ALPINE];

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
    accents: Vec<&'a Asset>,
}

struct SceneAssets {
    meshes: Vec<MeshAsset>,
    textures: Vec<TextureAsset>,
    bases: Vec<RecordBase>,
}

fn read_record<T: DeserializeOwned>(path: &Path) -> Result<T, Box<dyn Error>> {
    let file =
        File::open(path).map_err(|err| io::Error::other(format!("{}: {err}", path.display())))?;
    serde_json::from_reader(BufReader::new(file))
        .map_err(|err| io::Error::other(format!("{}: {err}", path.display())).into())
}

fn record_file(root: &Path, key: &str) -> io::Result<File> {
    let path = root.join(key);
    fs::create_dir_all(path.parent().expect("world record keys have parents"))?;
    File::create_new(path)
}

fn write_record(root: &Path, key: &str, value: &impl Serialize) -> Result<(), Box<dyn Error>> {
    let mut writer = BufWriter::new(record_file(root, key)?);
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
    let mut accents = Vec::new();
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
            Role::Rock
                if matches!(
                    asset.variant.as_str(),
                    "scarp-ledge" | "ridge-spire" | "mountain-buttress"
                ) =>
            {
                accents.push(asset);
                false
            }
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
        accents,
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
    records: &mut NativeAuthoring,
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
        let texture = TextureAsset {
            format: mundus_world::TextureFormat::BaseColorSrgb,
            id: asset.id.clone(),
            key,
            width,
            height,
        };
        let texture_key = records.texture(&asset.id, &texture)?;
        catalog.bases.push(
            records.base(
                &asset.id,
                None,
                AuthoredGeometry::Mesh(mesh.key.clone()),
                AuthoredMaterial {
                    alpha: asset
                        .alpha_cutoff
                        .map_or_else(BaseAlpha::default, |cutoff| BaseAlpha::Mask { cutoff }),
                    base_color_texture: Some(texture_key),
                    ..AuthoredMaterial::default()
                },
            )?,
        );
        catalog.textures.push(texture);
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

// Each summit has a compact crown and a broader shoulder, both oriented in XZ.
const SUMMITS: [([f32; 2], [f32; 2], f32, f32); 11] = [
    ([2600.0, 3400.0], [1000.0, 645.0], 1640.0, -0.22),
    ([3570.0, 2460.0], [860.0, 710.0], 1510.0, 0.43),
    ([4675.0, 3140.0], [1050.0, 760.0], 1730.0, -0.41),
    ([5780.0, 2510.0], [910.0, 690.0], 1570.0, 0.19),
    ([6640.0, 3610.0], [1080.0, 730.0], 1660.0, 0.47),
    ([7940.0, 2870.0], [960.0, 680.0], 1490.0, -0.32),
    ([2980.0, 6870.0], [920.0, 680.0], 1470.0, 0.35),
    ([4180.0, 7750.0], [1040.0, 755.0], 1700.0, -0.47),
    ([5500.0, 7020.0], [1110.0, 740.0], 1540.0, 0.30),
    ([6840.0, 7910.0], [1020.0, 770.0], 1650.0, -0.32),
    ([7910.0, 6760.0], [1000.0, 685.0], 1490.0, 0.56),
];

fn inland_distance(point @ [x, z]: [f32; 2]) -> f32 {
    let u = ((x - 5040.0 + 120.0 * (z / 1760.0).sin()) / 4590.0).abs();
    let v = ((z - 5155.0 - 130.0 * (x / 1280.0).sin()) / 4470.0).abs();
    let outline = (u.powi(8) + v.powi(8)).sqrt().sqrt().sqrt();
    (1.0 - outline) * 4510.0
        + 158.0 * noise(point, 915.0, SEED ^ 17)
        + 79.0 * noise(point, 297.0, SEED ^ 59)
        + 27.0 * noise(point, 114.0, SEED ^ 77)
}

fn moisture(point @ [x, z]: [f32; 2]) -> f32 {
    let distance = inland_distance(point).max(0.0);
    let coastal = 1.0 - smoothstep(260.0, 2160.0, distance);
    let rain_shadow = hill(point, [6750.0, 5100.0], [2150.0, 1070.0]);
    (0.52 + 0.24 * coastal - 0.23 * rain_shadow
        + 0.21 * noise([x, z], 1580.0, SEED ^ 43)
        + 0.15 * noise(point, 422.0, SEED ^ 93))
    .clamp(0.0, 1.0)
}

fn mountain(point @ [x, z]: [f32; 2]) -> f32 {
    let offset = (z - ROUTE_Z).abs();
    let belt = smoothstep(360.0, 1240.0, offset);
    if belt == 0.0 {
        return 0.0;
    }
    let wx = x + 159.0 * noise(point, 752.0, SEED ^ 41);
    let wz = z + 143.0 * noise(point, 711.0, SEED ^ 57);
    let mut first = 0.0_f32;
    let mut second = 0.0_f32;
    for ([cx, cz], radius, peak, tilt) in SUMMITS {
        let (u, v) = (wx - cx, wz - cz);
        let d = ellipse([u + tilt * v, v - tilt * u], [0.0; 2], radius);
        if d >= 9.0 {
            continue;
        }
        let shoulder = (-0.78 * d).exp();
        let crown = (-3.8 * d).exp();
        let m = peak * (0.68 * shoulder + 0.32 * crown);
        if m > first {
            (first, second) = (m, first);
        } else {
            second = second.max(m);
        }
    }
    let chiselled = 108.0 * (1.0 - noise([wx, wz], 429.0, SEED ^ 101).abs()) - 59.0
        + 34.0 * noise(point, 166.0, SEED ^ 127)
        + 13.0 * noise(point, 57.0, SEED ^ 211);
    let mass = first + second * 0.14 + smoothstep(175.0, 790.0, first) * chiselled;
    mass * belt
}

fn height(point @ [_, z]: [f32; 2]) -> f32 {
    let inland = inland_distance(point);
    let foreshore = (inland * 0.24).clamp(-185.0, 67.0);
    if inland <= 0.0 {
        return foreshore;
    }
    let lowland = 74.0
        + 52.0 * noise(point, 1493.0, SEED)
        + 31.0 * noise(point, 599.0, SEED ^ 7)
        + 13.0 * noise(point, 223.0, SEED ^ 9)
        + 5.6 * noise(point, 78.0, SEED ^ 11);
    let side = smoothstep(330.0, 1700.0, (z - ROUTE_Z).abs());
    let foothills = side * (47.0 + 38.0 * noise(point, 884.0, SEED ^ 47));
    let hero_shoulder = 58.0 * hill(point, [HERO[0] - 134.0, HERO[1] + 155.0], [416.0, 345.0]);
    let pass = 29.0 * hill(point, [5100.0, 5250.0], [1450.0, 600.0]);
    let upland = lowland + foothills + hero_shoulder + pass + mountain(point);
    // Round the highest summit profile without flattening it.
    let over = (upland - 1670.0).max(0.0);
    let rounded = upland - over + over / (1.0 + over / 124.0);
    blend(foreshore, rounded, smoothstep(48.0, 340.0, inland))
}

fn grove(point: [f32; 2]) -> f32 {
    let wet = moisture(point);
    let coast_fields = 0.55 * noise(point, 706.0, SEED ^ 73)
        + 0.31 * noise(point, 244.0, SEED ^ 97)
        + 0.14 * noise(point, 83.0, SEED ^ 137);
    let clearing = smoothstep(
        0.68,
        1.18,
        ellipse(point, [HERO[0] + 52.0, HERO[1] - 34.0], [277.0, 204.0]),
    );
    let valley_meadows = 1.0 - hill(point, [3760.0, 5410.0], [454.0, 246.0]);
    smoothstep(-0.29, 0.32, coast_fields + (wet - 0.5) * 0.65) * clearing * valley_meadows
}

fn material(point: [f32; 2], height: f32, slope: f32) -> u16 {
    if height <= 7.0 {
        return SAND;
    }
    let grain = noise(point, 121.0, SEED ^ 13);
    let snow_start = 1480.0 + 105.0 * noise(point, 880.0, SEED ^ 114) + grain * 42.0;
    if height > snow_start + 115.0 * (slope - 0.45).max(0.0) {
        return SNOW;
    }
    if slope > 0.63 + grain * 0.15 {
        return STONE;
    }
    if height > 985.0 + grain * 136.0 {
        return if slope > 0.38 + grain * 0.12 {
            STONE
        } else {
            ALPINE
        };
    }
    if grove(point) > 0.56 && height < 1070.0 {
        return FOREST_FLOOR;
    }
    let dryness = (0.56 - moisture(point)) * 2.0 + 0.24 * grain;
    if dryness > 0.24 {
        if slope > 0.38 { STONE } else { DRY_GRASS }
    } else {
        MEADOW
    }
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
            sample.material = material(point, sample.height, slope);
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

fn preferred<'a>(variants: &[&'a Asset], variant: &str, seed: u64) -> &'a Asset {
    variants
        .iter()
        .copied()
        .find(|asset| asset.variant == variant)
        .unwrap_or(variants[(hash(seed) % variants.len() as u64) as usize])
}

struct TreeSite {
    point: [f32; 2],
    height: f32,
    seed: u64,
    priority: f32,
}

fn tree_sites(terrain: &Terrain) -> Result<Vec<TreeSite>, Box<dyn Error>> {
    let mut sites = Vec::new();
    scatter(7.0, SEED ^ 0x13, |point, seed| {
        let surface = terrain
            .surface_at(point)
            .expect("scatter stays within terrain");
        if !(12.0..=1320.0).contains(&surface.height)
            || !GRASS_MATERIALS.contains(&surface.material)
        {
            return;
        }
        let canopy = grove(point);
        if canopy < 0.045 {
            return;
        }
        let biome_weight = match surface.material {
            FOREST_FLOOR => 0.18 + 0.82 * canopy,
            MEADOW => 0.25 * canopy * canopy,
            DRY_GRASS => 0.16 * canopy * canopy,
            ALPINE => 0.040 * canopy,
            _ => unreachable!("tree sites require a vegetated surface"),
        };
        let upper_woodland = 1.0 + 6.5 * smoothstep(490.0, 910.0, surface.height);
        let weight = biome_weight * upper_woodland;
        let priority = -(-unit(seed ^ 61)).ln_1p() / weight;
        sites.push(TreeSite {
            point,
            height: surface.height,
            seed,
            priority,
        });
    });
    if sites.len() <= TREE_COUNT {
        return Err(format!("only {} suitable sites for {TREE_COUNT} trees", sites.len()).into());
    }
    // Select exactly the authored population with a seeded, weighted draw.
    // Woodland dominates; low alpine and fragmented valley sites remain sparse.
    sites.select_nth_unstable_by(TREE_COUNT, |a, b| {
        a.priority.total_cmp(&b.priority).then(a.seed.cmp(&b.seed))
    });
    sites.truncate(TREE_COUNT);
    sites.sort_unstable_by(|a, b| {
        a.point[1]
            .total_cmp(&b.point[1])
            .then(a.point[0].total_cmp(&b.point[0]))
    });
    Ok(sites)
}

fn tree_family<'a>(veg: &Vegetation<'a>, site: &TreeSite) -> (&'a Asset, &'a Asset) {
    let TreeSite {
        point,
        height,
        seed,
        ..
    } = *site;
    let wet = moisture(point);
    let coast = 1.0 - smoothstep(460.0, 2250.0, inland_distance(point));
    let uplift = smoothstep(180.0, 590.0, height);
    let foothills = 4.0 * uplift * (1.0 - uplift);
    let wet_lowland = (1.0 - smoothstep(112.0, 325.0, height)) * smoothstep(0.5, 0.8, wet);
    let grove = smoothstep(-0.31, 0.48, noise(point, 391.0, SEED ^ 0x514));
    let weight = |variant: &str| match variant {
        "woody-alder" => wet_lowland * (0.65 + 1.35 * grove),
        "silver-birch" => 0.12 + 0.62 * foothills + 0.36 * grove * (1.0 - uplift),
        "coast-spruce" => 0.08 + 1.18 * coast * (1.0 - uplift) * (0.45 + 0.55 * grove),
        "valley-oak" => 0.10 + 1.42 * (1.0 - uplift) * (1.0 - 0.57 * wet_lowland),
        "highland-fir" => 0.19 + 1.75 * uplift,
        "alpine-snag" => 5.8 * smoothstep(590.0, 970.0, height),
        _ => 0.10,
    };
    let total = veg
        .trees
        .iter()
        .map(|(trunk, _)| weight(&trunk.variant))
        .sum::<f32>();
    let mut draw = unit(seed ^ 313) * total;
    for &pair @ (trunk, _) in &veg.trees {
        draw -= weight(&trunk.variant);
        if draw < 0.0 {
            return pair;
        }
    }
    veg.trees[(hash(seed ^ 317) % veg.trees.len() as u64) as usize]
}

#[derive(Serialize)]
struct OutcropSeating {
    id: String,
    old_xz: [f32; 2],
    new_xz: [f32; 2],
    old_base_y_m: f32,
    new_base_y_m: f32,
    old_support_floor_y_m: f32,
    new_support_floor_y_m: f32,
    old_base_above_support_floor_m: f32,
    new_base_above_support_floor_m: f32,
    visible_height_above_center_m: f32,
}

fn seat_outcrop(
    terrain: &Terrain,
    anchor: [f32; 2],
    yaw: f32,
    mesh: &MeshAsset,
    id: String,
) -> (Placement, OutcropSeating) {
    let anchor = Vec2::from_array(anchor);
    let [min_x, min_y, min_z] = mesh.bounds.min;
    let [max_x, max_y, max_z] = mesh.bounds.max;
    let height = max_y - min_y;
    let rotation = Quat::from_rotation_y(yaw);
    let to_world = |p: Vec2| {
        let p = rotation * Vec3::new(p.x, 0.0, p.y);
        Vec2::new(p.x, p.z)
    };
    let min = Vec2::new(min_x, min_z);
    let max = Vec2::new(max_x, max_z);
    let corners = [min, max, Vec2::new(min_x, max_z), Vec2::new(max_x, min_z)].map(to_world);
    // A coarse page cell spans at most 16 m per side. Include its furthest
    // possible triangle vertex when bounding the height under this footprint.
    let margin = 4.0 * LAYOUT.spacing * std::f32::consts::SQRT_2;
    let offset_min = corners.into_iter().reduce(Vec2::min).unwrap() - Vec2::splat(margin);
    let offset_max = corners.into_iter().reduce(Vec2::max).unwrap() + Vec2::splat(margin);
    let assess = |point: Vec2| {
        let start = ((point + offset_min) / LAYOUT.spacing).ceil().as_uvec2();
        let end = ((point + offset_max) / LAYOUT.spacing).floor().as_uvec2();
        let mut floor = f32::INFINITY;
        for z in start.y..=end.y {
            for x in start.x..=end.x {
                let sample_point = Vec2::new(x as f32, z as f32) * LAYOUT.spacing - point;
                let local = rotation.conjugate() * Vec3::new(sample_point.x, 0.0, sample_point.y);
                if (min_x - margin..=max_x + margin).contains(&local.x)
                    && (min_z - margin..=max_z + margin).contains(&local.z)
                {
                    floor = floor.min(
                        terrain
                            .sample([x, z])
                            .expect("outcrop footprint is inland")
                            .height,
                    );
                }
            }
        }
        let center = terrain
            .surface_at(point.to_array())
            .expect("outcrop is inland")
            .height;
        let old_rule_y = center - 0.34 * height;
        let base = old_rule_y.min(floor - 6.0);
        (old_rule_y, floor, base, base + height - center)
    };
    let (old_base, old_floor, mut base, mut visible) = assess(anchor);
    let mut point = anchor;
    let mut floor = old_floor;
    if visible < 0.40 * height {
        let mut best = visible;
        for z in -4_i32..=4 {
            for x in -4_i32..=4 {
                if x * x + z * z > 16 || (x == 0 && z == 0) {
                    continue;
                }
                let offset = Vec2::new(x as f32, z as f32) * 32.0;
                let candidate = anchor + offset;
                let (_, candidate_floor, candidate_base, candidate_visible) = assess(candidate);
                let score = candidate_visible - 0.15 * offset.length();
                if score > best {
                    best = score;
                    point = candidate;
                    base = candidate_base;
                    floor = candidate_floor;
                    visible = candidate_visible;
                }
            }
        }
    }
    let placement = placement(
        id.clone(),
        mesh.id.clone(),
        point.to_array(),
        base - min_y,
        yaw,
    );
    let evidence = OutcropSeating {
        id,
        old_xz: anchor.to_array(),
        new_xz: point.to_array(),
        old_base_y_m: old_base,
        new_base_y_m: base,
        old_support_floor_y_m: old_floor,
        new_support_floor_y_m: floor,
        old_base_above_support_floor_m: old_base - old_floor,
        new_base_above_support_floor_m: base - floor,
        visible_height_above_center_m: visible,
    };
    (placement, evidence)
}

fn placements(
    terrain: &Terrain,
    veg: &Vegetation<'_>,
    meshes: &[MeshAsset],
) -> Result<(Vec<Placement>, Vec<OutcropSeating>), Box<dyn Error>> {
    let mut items = Vec::with_capacity(TREE_COUNT * 2);
    for (tree, site) in tree_sites(terrain)?.into_iter().enumerate() {
        let (trunk, crown) = tree_family(veg, &site);
        let TreeSite {
            point,
            height,
            seed,
            ..
        } = site;
        let yaw = unit(seed ^ 103) * std::f32::consts::TAU;
        let root = height - 0.19;
        items.push(placement(
            format!("tree-{tree:06}-trunk"),
            trunk.id.clone(),
            point,
            root,
            yaw,
        ));
        items.push(placement(
            format!("tree-{tree:06}-crown"),
            crown.id.clone(),
            point,
            root,
            yaw,
        ));
    }

    let mut shrubs = 0;
    scatter(18.0, SEED ^ 0x61, |point, seed| {
        let surface = terrain
            .surface_at(point)
            .expect("scatter stays within terrain");
        if surface.height < 7.0
            || surface.height > 1430.0
            || matches!(surface.material, STONE | SAND | SNOW)
        {
            return;
        }
        let edge = (1.0 - (grove(point) - 0.44).abs() * 2.3).max(0.0);
        let patch = smoothstep(-0.24, 0.68, noise(point, 233.0, SEED ^ 191));
        let threshold = 0.018
            + 0.15 * edge * patch
            + if surface.material == ALPINE {
                0.08
            } else {
                0.0
            };
        if unit(seed ^ 451) >= threshold {
            return;
        }
        let kind = if surface.height > 690.0 || moisture(point) > 0.66 {
            "alpine-willow"
        } else {
            "dry-juniper"
        };
        items.push(placement(
            format!("shrub-{shrubs:06}"),
            preferred(&veg.shrubs, kind, seed ^ 103).id.clone(),
            point,
            surface.height - 0.22,
            unit(seed ^ 301) * std::f32::consts::TAU,
        ));
        shrubs += 1;
    });

    let mut rocks = 0;
    scatter(19.5, SEED ^ 0xa0, |point, seed| {
        let surface = terrain
            .surface_at(point)
            .expect("scatter stays within terrain");
        if surface.height < 5.0 || surface.height > 1705.0 {
            return;
        }
        let talus = matches!(surface.material, STONE | ALPINE) && surface.height > 450.0;
        let fractured = smoothstep(0.09, 0.73, noise(point, 296.0, SEED ^ 97));
        let threshold = if talus {
            0.052 + 0.26 * fractured
        } else {
            0.008 + 0.09 * fractured
        };
        if unit(seed ^ 513) >= threshold {
            return;
        }
        let kind = if talus {
            "talus-block"
        } else {
            "granite-erratic"
        };
        items.push(placement(
            format!("rock-{rocks:06}"),
            preferred(&veg.rocks, kind, seed ^ 104).id.clone(),
            point,
            surface.height - 0.47,
            unit(seed ^ 301) * std::f32::consts::TAU,
        ));
        rocks += 1;
    });

    let ridge_outcrops = [
        ([2865.0, 3800.0], 1.42, "mountain-buttress"),
        ([4350.0, 3610.0], 1.09, "ridge-spire"),
        ([4990.0, 3630.0], 2.37, "mountain-buttress"),
        ([5960.0, 3100.0], 0.83, "ridge-spire"),
        ([6290.0, 4100.0], 0.60, "mountain-buttress"),
        ([7340.0, 3300.0], 2.60, "ridge-spire"),
        ([3815.0, 7240.0], 1.28, "mountain-buttress"),
        ([5740.0, 6560.0], 1.61, "ridge-spire"),
        ([6750.0, 7350.0], 2.08, "mountain-buttress"),
        ([7460.0, 6260.0], 0.41, "ridge-spire"),
    ];
    let mut outcrop_evidence = Vec::with_capacity(ridge_outcrops.len());
    for (index, (point, yaw, variant)) in ridge_outcrops.into_iter().enumerate() {
        if veg.accents.is_empty() {
            break;
        }
        let asset = preferred(&veg.accents, variant, SEED ^ index as u64);
        let mesh = meshes
            .iter()
            .find(|mesh| mesh.id == asset.id)
            .expect("each asset was cooked");
        let (outcrop, seating) = seat_outcrop(
            terrain,
            point,
            yaw,
            mesh,
            format!("ridge-outcrop-{index:02}"),
        );
        items.push(outcrop);
        outcrop_evidence.push(seating);
    }
    Ok((items, outcrop_evidence))
}

#[derive(Serialize)]
struct GrassEvidence {
    covered_square_meters_at_cell_centers_by_material: [u64; 7],
    dominant_pages_by_material: [u32; 7],
    maximum_page_candidates: usize,
    dense_foreground_pages: usize,
}

fn grass(terrain: &Terrain) -> (Vec<GrassPatch>, GrassEvidence) {
    let mut patches = Vec::new();
    let mut evidence = GrassEvidence {
        covered_square_meters_at_cell_centers_by_material: [0; 7],
        dominant_pages_by_material: [0; 7],
        maximum_page_candidates: 0,
        dense_foreground_pages: 0,
    };
    for coord @ [x, z] in LAYOUT.pages() {
        let [min, max] = LAYOUT
            .page_bounds(coord)
            .expect("enumerated terrain pages exist");
        let center = [f32::midpoint(min[0], max[0]), f32::midpoint(min[1], max[1])];
        let mut by_material = [0_u16; SNOW as usize + 1];
        let [columns, rows] = [
            ((max[0] - min[0]) / LAYOUT.spacing) as u32,
            ((max[1] - min[1]) / LAYOUT.spacing) as u32,
        ];
        for row in 0..rows {
            for col in 0..columns {
                let point = [
                    min[0] + (col as f32 + 0.5) * LAYOUT.spacing,
                    min[1] + (row as f32 + 0.5) * LAYOUT.spacing,
                ];
                let surface = terrain
                    .surface_at(point)
                    .expect("page cell center is inside terrain");
                by_material[surface.material as usize] += 1;
            }
        }
        let cover = |material| by_material[material as usize];
        for material in GRASS_MATERIALS {
            evidence.covered_square_meters_at_cell_centers_by_material[material as usize] +=
                u64::from(cover(material)) * LAYOUT.spacing.powi(2) as u64;
        }
        let dominant = GRASS_MATERIALS
            .into_iter()
            .max_by_key(|&material| cover(material))
            .expect("grass materials are defined");
        if cover(dominant) == 0 {
            continue;
        }
        let lush = moisture(center);
        let front = ellipse(center, [HERO[0] + 70.0, HERO[1] - 55.0], [158.0, 100.0]) <= 1.0;
        evidence.dense_foreground_pages += usize::from(front && dominant == MEADOW);
        let (density, blade_height, color) = match dominant {
            MEADOW if front => (27.5, [0.24, 0.67], [0.23, 0.51, 0.115]),
            MEADOW => (
                16.0 + 11.0 * lush,
                [0.22, 0.47 + 0.24 * lush],
                [0.33 - 0.12 * lush, 0.4 + 0.17 * lush, 0.19 - 0.065 * lush],
            ),
            DRY_GRASS => (6.0 + 7.0 * lush, [0.16, 0.40], [0.39, 0.42, 0.17]),
            FOREST_FLOOR => (6.5 + 6.0 * lush, [0.14, 0.44], [0.25, 0.38, 0.14]),
            ALPINE => (2.0 + 6.0 * lush, [0.10, 0.28], [0.36, 0.41, 0.23]),
            _ => unreachable!("above-sea vegetation has a grass profile"),
        };
        evidence.dominant_pages_by_material[dominant as usize] += 1;
        let candidates = ((max[0] - min[0]) * (max[1] - min[1]) * density).round() as usize;
        evidence.maximum_page_candidates = evidence.maximum_page_candidates.max(candidates);
        patches.push(GrassPatch {
            id: format!("grass-{x:03}-{z:03}"),
            min,
            max,
            density,
            seed: hash(SEED ^ 0x9632 ^ (u64::from(z) << 32) ^ u64::from(x)),
            blade_height,
            blade_width: 0.026 + lush * 0.012,
            color,
            terrain_materials: GRASS_MATERIALS.to_vec(),
        });
    }
    (patches, evidence)
}

fn water() -> WaterSurface {
    let [left, _, near] = SPACE_BOUNDS.min;
    let [right, _, far] = SPACE_BOUNDS.max;
    WaterSurface {
        id: "coastal-ocean".into(),
        vertices: vec![
            [left, 0.0, near],
            [right, 0.0, near],
            [right, 0.0, far],
            [left, 0.0, far],
        ],
        triangles: vec![[0, 2, 1], [0, 3, 2]],
        color: [0.055, 0.22, 0.33],
        opacity: 0.88,
        flow: [-0.15, 0.24],
        wave_scale: 96.0,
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

#[derive(Serialize)]
struct TerrainEvidence {
    total_dry_square_meters: f64,
    connected_dry_square_meters: f64,
    height_limits_m: [f32; 2],
    central_route_height_limits_m: [f32; 2],
    central_route_max_within_64_m: f32,
    boundary_height_limits_m: [f32; 2],
    flight_x_m: [f32; 2],
    flight_z_m: f32,
    recommended_flight_y_m: f32,
}

fn sightline_ground(terrain: &Terrain, pose: Pose) -> [(f32, f32); 7] {
    let eye = Vec3::from_array(pose.translation);
    let forward = Quat::from_array(pose.rotation) * Vec3::NEG_Z;
    let heading = Vec3::new(forward.x, 0.0, forward.z).normalize();
    [4.0, 16.0, 32.0, 64.0, 128.0, 256.0, 512.0].map(|distance| {
        let point = eye + heading * distance;
        let ground = terrain
            .surface_at([point.x, point.z])
            .expect("viewpoint sightline remains inside terrain");
        (distance, ground.height)
    })
}

fn dry_triangle_fraction(a: f32, b: f32, c: f32) -> f64 {
    let mut heights = [f64::from(a), f64::from(b), f64::from(c)];
    heights.sort_unstable_by(f64::total_cmp);
    let [lo, mid, hi] = heights;
    if lo >= 0.0 {
        1.0
    } else if hi <= 0.0 {
        0.0
    } else if mid <= 0.0 {
        (hi / (hi - lo)) * (hi / (hi - mid))
    } else {
        1.0 - (lo / (lo - mid)) * (lo / (lo - hi))
    }
}

fn extrema(values: impl Iterator<Item = f32>) -> [f32; 2] {
    values.fold([f32::INFINITY, f32::NEG_INFINITY], |[low, high], y| {
        [low.min(y), high.max(y)]
    })
}

fn terrain_evidence(terrain: &Terrain) -> TerrainEvidence {
    let [w, d] = LAYOUT.dimensions.map(|n| n as usize);
    let height = |i: usize| terrain.samples[i].height;
    let center = (d / 2) * w + w / 2;
    assert!(height(center) > 0.0, "central landmass is dry");
    let mut connected = vec![false; w * d];
    let mut visit = VecDeque::from([center]);
    connected[center] = true;
    while let Some(index) = visit.pop_front() {
        let [x, z] = [(index % w) as isize, (index / w) as isize];
        for [dx, dz] in [[-1, 0], [1, 0], [0, -1], [0, 1], [-1, 1], [1, -1]] {
            let [x, z] = [x + dx, z + dz];
            if x >= 0 && (x as usize) < w && z >= 0 && (z as usize) < d {
                let adjacent = z as usize * w + x as usize;
                if !connected[adjacent] && height(adjacent) > 0.0 {
                    connected[adjacent] = true;
                    visit.push_back(adjacent);
                }
            }
        }
    }
    let mut total_dry = 0.0;
    let mut connected_dry = 0.0;
    let half_cell = f64::from(LAYOUT.spacing).powi(2) * 0.5;
    for z in 0..d - 1 {
        for x in 0..w - 1 {
            let i = z * w + x;
            for triangle in [[i, i + w, i + 1], [i + 1, i + w, i + w + 1]] {
                let [a, b, c] = triangle.map(height);
                let area = half_cell * dry_triangle_fraction(a, b, c);
                total_dry += area;
                if triangle.into_iter().any(|vertex| connected[vertex]) {
                    connected_dry += area;
                }
            }
        }
    }
    let row = (ROUTE_Z / LAYOUT.spacing) as usize;
    let flight_x_m = [224.0, WIDTH - 224.0];
    let range =
        (flight_x_m[0] / LAYOUT.spacing) as usize..=(flight_x_m[1] / LAYOUT.spacing) as usize;
    let routes = extrema(range.clone().map(|x| height(row * w + x)));
    let margin = (64.0 / LAYOUT.spacing) as usize;
    let corridor = extrema(
        (row - margin..=row + margin).flat_map(|z| range.clone().map(move |x| height(z * w + x))),
    );
    let boundary = extrema(
        (0..w)
            .flat_map(|x| [height(x), height((d - 1) * w + x)])
            .chain((1..d - 1).flat_map(|z| [height(z * w), height(z * w + w - 1)])),
    );
    TerrainEvidence {
        total_dry_square_meters: total_dry,
        connected_dry_square_meters: connected_dry,
        height_limits_m: extrema(terrain.samples.iter().map(|sample| sample.height)),
        central_route_height_limits_m: routes,
        central_route_max_within_64_m: corridor[1],
        boundary_height_limits_m: boundary,
        flight_x_m,
        flight_z_m: ROUTE_Z,
        recommended_flight_y_m: (corridor[1] + 70.0).max(250.0).ceil(),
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

fn write_lod_categories(root: &Path) -> io::Result<()> {
    record_file(root, &LodCategories::key(WORLD))?.write_all(LOD_CATEGORIES)
}

fn cook_lod_category_overlay(output: &Path) -> Result<(), Box<dyn Error>> {
    ready_destination(output)?;
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let stage = tempfile::tempdir_in(parent)?;
    let source = stage.path().join("source");
    write_lod_categories(&source)?;
    let packed = stage.path().join("pack");
    publish(&Vfs::new(vec![Mount::loose(&source)?]), &packed)?;
    ready_destination(output)?;
    fs::rename(packed, output)?;
    Ok(())
}

fn generate(
    assets_folder: &Path,
    cooker: &Path,
    output: &Path,
    previous: Option<&Path>,
) -> Result<(), Box<dyn Error>> {
    ready_destination(output)?;
    PackedPlacementStartup::from_bytes(PACKED_PLACEMENT_STARTUP)?;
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
    let mut records = NativeAuthoring::from_previous(PACKAGE.parse()?, previous)?;
    let assets = convert_assets(
        &cooker,
        &assets_folder,
        stage.path(),
        products.path(),
        &asset_set.assets,
        &mut records,
    )?;
    let terrain = terrain();
    let land = terrain_evidence(&terrain);
    if land.connected_dry_square_meters < 70_000_000.0 {
        return Err(format!(
            "connected land is only {:.3} km²",
            land.connected_dry_square_meters / 1_000_000.0
        )
        .into());
    }
    let spawn = viewpoint(&terrain, HERO, [4140.0, 420.0, 3800.0]);
    let coast = viewpoint(&terrain, COAST_VIEW, [456.51, 0.0, 5471.52]);
    let pass = viewpoint(&terrain, PASS_VIEW, [5500.0, 1200.0, 7020.0]);
    let (placements, outcrop_evidence) = placements(&terrain, &vegetation, &assets.meshes)?;
    let (grass_patches, grass_evidence) = grass(&terrain);
    let mut tree_variants = BTreeMap::new();
    for tree in placements.iter().take(TREE_COUNT * 2).step_by(2) {
        *tree_variants.entry(tree.base.as_str()).or_insert(0) += 1;
    }
    let density_summary = serde_json::json!({
        "tree_positions": TREE_COUNT,
        "tree_positions_by_trunk": tree_variants,
        "shrubs": placements.iter().filter(|placement| placement.id.starts_with("shrub-")).count(),
        "rocks": placements.iter().filter(|placement| placement.id.starts_with("rock-")).count(),
        "ridge_outcrops": placements.iter().filter(|placement| placement.id.starts_with("ridge-outcrop-")).count(),
        "grass": grass_evidence,
    });
    let sightlines = serde_json::json!({
        "hero": sightline_ground(&terrain, spawn),
        "coast": sightline_ground(&terrain, coast),
        "mountain_pass": sightline_ground(&terrain, pass),
    });
    let index = WorldIndex {
        version: WORLD_INDEX_FORMAT_VERSION,
        record_bases: assets.bases,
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
        meshes: assets.meshes,
    };
    let scene = SpaceScene {
        version: WORLD_FORMAT_VERSION,
        space: WORLD.into(),
        placements,
        grass_patches,
        terrain: Some(terrain),
        terrain_pages: None,
        sun: Some(Sun {
            direction: [0.76, -0.37, 0.53],
            color: [1.0; 3],
            illuminance: 130_000.0,
            shadows: true,
            shadow_distance: 5800.0,
        }),
        water_surfaces: vec![water()],
    };
    write_record(stage.path(), WORLD_INDEX_KEY, &index)?;
    records.write(stage.path(), true)?;
    write_lod_categories(stage.path())?;
    record_file(stage.path(), PackedPlacementStartup::KEY)?.write_all(PACKED_PLACEMENT_STARTUP)?;
    for (key, bytes) in FOREST_SETTINGS {
        record_file(stage.path(), key)?.write_all(bytes)?;
    }
    write_record(stage.path(), SCENE, &scene)?;
    write_record(
        stage.path(),
        "viewpoints.json",
        &serde_json::json!({
            "space": WORLD, "hero": spawn, "coast": coast, "mountain_pass": pass,
            "terrain_evidence": land,
            "ridge_outcrop_seating": outcrop_evidence,
            "sightline_distance_and_ground_elevation_m": sightlines,
            "vegetation_evidence": density_summary,
        }),
    )?;
    let validated_index = Arc::new(WorldIndex::from_bytes(&fs::read(
        stage.path().join(WORLD_INDEX_KEY),
    )?)?);
    let vfs = Vfs::new(vec![Mount::loose(stage.path())?]);
    let catalog = open_generated_catalog(&validated_index, &vfs)?;
    let world = NativeWorld::new(validated_index, catalog)?;
    LodCategories::from_bytes(&world, LOD_CATEGORIES)?;
    let space = world
        .space(WORLD)
        .ok_or("missing generated Coastal Highlands space")?;
    let validated_scene = SpaceScene::from_bytes(&fs::read(stage.path().join(&space.scene))?)?;
    world.check_scene(space, &validated_scene)?;
    ready_destination(output)?;
    fs::rename(stage.path(), output)?;

    println!(
        "Coastal Highlands (WorldIndex v{WORLD_INDEX_FORMAT_VERSION}): {TREE_COUNT} tree pairs, {} placements, {} grass pages",
        scene.placements.len(),
        scene.grass_patches.len()
    );
    println!("Hero spawn: {}", serde_json::to_string(&spawn)?);
    println!("Coastal viewpoint: {}", serde_json::to_string(&coast)?);
    println!("Mountain viewpoint: {}", serde_json::to_string(&pass)?);
    println!("Terrain: {}", serde_json::to_string(&land)?);
    println!("Vegetation: {density_summary}");
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    const USAGE: &str = "usage: coastal_highlands --assets <dcc> --cooker <mundus-cook-exe> --output <new-authoring-dir> [--previous-records <package.kdl>]\n       coastal_highlands --lod-category-overlay <new-pack-dir>";
    let args: Vec<_> = env::args_os().skip(1).collect();
    if let [flag, output] = args.as_slice()
        && flag == "--lod-category-overlay"
    {
        return cook_lod_category_overlay(Path::new(output));
    }
    let [
        assets_flag,
        assets,
        cooker_flag,
        cooker,
        output_flag,
        output,
        extra @ ..,
    ] = args.as_slice()
    else {
        return Err(USAGE.into());
    };
    if assets_flag != "--assets" || cooker_flag != "--cooker" || output_flag != "--output" {
        return Err(USAGE.into());
    }
    let previous = match extra {
        [] => None,
        [flag, path] if flag == "--previous-records" => Some(Path::new(path)),
        _ => return Err(USAGE.into()),
    };
    generate(
        Path::new(assets),
        Path::new(cooker),
        Path::new(output),
        previous,
    )
}
