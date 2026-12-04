//! Extend a Coastal Highlands authoring mount through the ordinary asset converters.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Write};
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::Instant;

use glam::{Quat, Vec3};
use mundus_cook::staged_file;
use mundus_records::RecordKey;
use mundus_vfs::{Mount, Vfs};
use mundus_world::{
    NativeWorld, Placement, Pose, RecordBase, SpaceScene, Terrain, TerrainLayout, USER_LAYER_KEY,
    WORLD_FORMAT_VERSION, WORLD_INDEX_KEY, WorldIndex, WorldRepresentation,
    records_native::authoring::{
        AuthoredGeometry, AuthoredMaterial, NativeAuthoring, open_generated_catalog,
    },
};
use serde::{Serialize, de::DeserializeOwned};

mod assets;
mod evidence;
mod settings;

type Error = Box<dyn std::error::Error>;
const WORLD: &str = "coastal-highlands";
const DEFAULT_SEED: u64 = 7331;
const DEFAULT_ASSETS: u32 = 3072;
const ROUTE_ZONES: u32 = 32;
const ROUTE_BAND_METERS: f32 = 1_000.0;
const USAGE: &str = "\
coastal_streaming_corpus generate <coastal-authoring> <new-dir> [--assets N] [--seed N] [--jobs N]
    Defaults: 3072 meshes and base-color textures with 768 maps of each additional material slot.
    Uses seed 7331 and up to four workers by default.
    Writes the extended mount to <new-dir>/authoring and source digests to generation.json.
coastal_streaming_corpus verify <extended-authoring> <packed-world>
    Validates the expanded packed world and prints resource and placement evidence.";

fn main() -> Result<(), Error> {
    let args: Vec<_> = env::args_os().skip(1).map(PathBuf::from).collect();
    match args.as_slice() {
        [flag] if flag == Path::new("--help") => println!("{USAGE}"),
        [mode, input, output, flags @ ..] if mode == Path::new("generate") => {
            generate(input, output, Options::parse(flags)?)?;
        }
        [mode, authoring, packed] if mode == Path::new("verify") => {
            evidence::verify(authoring, packed)?;
        }
        _ => return Err(USAGE.into()),
    }
    Ok(())
}

struct Options {
    assets: NonZeroU32,
    seed: u64,
    jobs: NonZeroUsize,
}

impl Options {
    fn parse(mut flags: &[PathBuf]) -> Result<Self, Error> {
        let mut options = Self {
            assets: NonZeroU32::new(DEFAULT_ASSETS).unwrap(),
            seed: DEFAULT_SEED,
            jobs: thread::available_parallelism()
                .unwrap_or(NonZeroUsize::MIN)
                .min(4.try_into()?),
        };
        while let [flag, value, rest @ ..] = flags {
            let value = value.to_str().ok_or("expected a numeric flag value")?;
            match flag.to_str() {
                Some("--assets") => options.assets = value.parse()?,
                Some("--seed") => options.seed = value.parse()?,
                Some("--jobs") => options.jobs = value.parse()?,
                _ => return Err(format!("unknown option {}\n{USAGE}", flag.display()).into()),
            }
            flags = rest;
        }
        if !flags.is_empty() {
            return Err(format!("missing value for {}\n{USAGE}", flags[0].display()).into());
        }
        Ok(options)
    }
}

fn generate(input: &Path, output: &Path, options: Options) -> Result<(), Error> {
    let started = Instant::now();
    let input = input.canonicalize()?;
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    if parent.starts_with(&input) {
        return Err("choose an output outside the original authoring mount".into());
    }
    let output = parent.join(
        output
            .file_name()
            .ok_or("expected a new output directory name")?,
    );
    require_new(&output)?;
    let stage = tempfile::Builder::new()
        .prefix(".coastal-streaming-")
        .tempdir_in(parent)?;
    let authoring = stage.path().join("authoring");
    let source = Vfs::new(vec![Mount::loose(&input)?]);
    let mut index = WorldIndex::from_bytes(&source.read(WORLD_INDEX_KEY)?)?;
    if index.id != WORLD || index.representation != WorldRepresentation::Authoring {
        return Err("expected an authoring mount for Coastal Highlands".into());
    }
    let scene_key = index
        .space(WORLD)
        .ok_or("expected a Coastal Highlands space")?
        .scene
        .clone();
    let original_scene = input.join(&scene_key).canonicalize()?;
    if !original_scene.starts_with(&input) {
        return Err("the Coastal scene leaves its authoring mount".into());
    }
    let mut scene: SpaceScene = read_json(&original_scene)?;
    if scene.space != WORLD || scene.version != WORLD_FORMAT_VERSION {
        return Err("expected the current Coastal Highlands authoring scene".into());
    }
    if index
        .meshes
        .iter()
        .any(|mesh| mesh.id.starts_with(assets::PREFIX))
        || index
            .textures
            .iter()
            .any(|texture| texture.id.starts_with(assets::PREFIX))
        || index
            .record_bases
            .iter()
            .any(|base| base.id.starts_with(assets::PREFIX))
        || scene
            .placements
            .iter()
            .any(|placement| placement.id.starts_with(assets::PREFIX))
    {
        return Err("expected an original mount without the expanded streaming corpus".into());
    }
    for key in source.keys()? {
        if key == USER_LAYER_KEY {
            return Err("expected an original mount without an embedded user layer".into());
        }
        if key == assets::ASSETS
            || key
                .strip_prefix(assets::ASSETS)
                .is_some_and(|suffix| suffix.starts_with('/'))
        {
            return Err("the original mount already uses the generated asset directory".into());
        }
        if key != WORLD_INDEX_KEY && key != scene_key {
            let mut file = staged_file(&authoring, &key)?;
            source.copy_exact_to(&key, source.resource_len(&key)?, &mut file)?;
        }
    }

    let terrain = scene
        .terrain
        .as_ref()
        .ok_or("the Coastal authoring scene needs terrain samples")?;
    let route = Route::new(TerrainLayout::from(terrain))?;
    let product_start = Instant::now();
    let products = build_assets(&authoring, stage.path(), &options)?;
    let product_time = product_start.elapsed();
    let coastal =
        NativeAuthoring::read(&input)?.ok_or("Coastal source needs its Records ledger")?;
    let mut records = NativeAuthoring::new(coastal.id.clone(), Some(coastal))?;
    let mut texture_keys = BTreeMap::new();
    let original_placements = scene.placements.len();
    let original_textures = index.textures.len();
    let mut mesh_source = blake3::Hasher::new();
    let mut texture_source = blake3::Hasher::new();
    let shared_textures = products.len().min(32);
    for product in &products {
        mesh_source.update(product.mesh_source.as_bytes());
        for texture in product.textures() {
            texture_source.update(texture.source.as_bytes());
            let asset = &texture.asset;
            texture_keys.insert(asset.id.as_str(), records.texture(&asset.id, asset)?);
        }
        let number = product.number;
        let id = &product.mesh.id;
        index
            .record_bases
            .push(base(&mut records, &texture_keys, id, product, product)?);
        scene
            .placements
            .push(placement(terrain, route, options.seed, number, 0, id, id)?);
        if number.is_multiple_of(3) {
            scene.placements.push(placement(
                terrain,
                route,
                options.seed,
                number,
                1,
                &format!("{id}-repeat"),
                id,
            )?);
        }
        if matches!(number % 12, 0 | 5 | 10) && number as usize >= shared_textures {
            let color = &products[(number as usize / 4) % shared_textures];
            let shared = format!("{id}-shared-texture");
            index
                .record_bases
                .push(base(&mut records, &texture_keys, &shared, product, color)?);
            scene.placements.push(placement(
                terrain,
                route,
                options.seed,
                number,
                2,
                &shared,
                &shared,
            )?);
        }
    }
    for product in products {
        index.meshes.push(product.mesh);
        index.textures.push(product.base_color.asset);
        index.textures.extend(
            product
                .normal
                .into_iter()
                .chain(product.metallic_roughness)
                .map(|texture| texture.asset),
        );
    }
    let texture_count = index.textures.len() - original_textures;

    let index_path = authoring.join(WORLD_INDEX_KEY);
    let scene_path = authoring.join(&scene_key);
    fs::create_dir_all(index_path.parent().unwrap())?;
    fs::create_dir_all(scene_path.parent().unwrap())?;
    write_json(&index_path, &index)?;
    records.write(&authoring, false)?;
    let authored = Arc::new(WorldIndex::from_bytes(&fs::read(&index_path)?)?);
    let vfs = Vfs::new(vec![Mount::loose(&authoring)?]);
    let catalog = open_generated_catalog(&authored, &vfs)?;
    let world = NativeWorld::new(authored, catalog)?;
    let space = world
        .space(WORLD)
        .ok_or("missing generated Coastal Highlands space")?;
    world.check_scene(space, &scene)?;
    write_json(&scene_path, &scene)?;
    settings::fit_authoring_grants(&authoring, &index, scene.placements.len())?;
    write_json(
        &stage.path().join("generation.json"),
        &serde_json::json!({
            "meshes_added": options.assets,
            "textures_added": texture_count,
            "seed": options.seed,
            "placements_added": scene.placements.len() - original_placements,
            "generated_mesh_sources_blake3": mesh_source.finalize().to_hex().as_str(),
            "generated_png_sources_blake3": texture_source.finalize().to_hex().as_str(),
            "route": route,
        }),
    )?;
    require_new(&output)?;
    fs::rename(stage.path(), &output)?;
    println!(
        "Published {} meshes and {texture_count} textures to {} in {:.3} s ({:.3} s asset preparation).",
        options.assets,
        output.display(),
        started.elapsed().as_secs_f64(),
        product_time.as_secs_f64(),
    );
    Ok(())
}

fn build_assets(
    authoring: &Path,
    stage: &Path,
    options: &Options,
) -> Result<Vec<assets::Product>, Error> {
    assets::prepare(authoring)?;
    let count = options.assets.get();
    let jobs = options.jobs.get().min(count as usize);
    let next = AtomicU32::new(0);
    let mut products = thread::scope(|scope| {
        let next = &next;
        let mut workers = Vec::with_capacity(jobs);
        for _ in 0..jobs {
            let scratch = tempfile::tempdir_in(stage)?;
            workers.push(thread::Builder::new().spawn_scoped(scope, move || {
                let jobs = std::iter::from_fn(|| {
                    next.try_update(Ordering::Relaxed, Ordering::Relaxed, |number| {
                        (number < count).then(|| number + 1)
                    })
                    .ok()
                });
                let result = jobs
                    .map(|number| {
                        assets::build(number, options.seed, scratch.path(), authoring)
                            .map_err(|error| format!("asset {number}: {error}"))
                    })
                    .collect::<Result<Vec<_>, _>>();
                if result.is_err() {
                    next.store(count, Ordering::Relaxed);
                }
                result
            })?);
        }
        let mut products = Vec::new();
        for worker in workers {
            products.extend(worker.join().map_err(|_| "asset worker panicked")??);
        }
        Ok::<_, Error>(products)
    })?;
    products.sort_unstable_by_key(|product| product.number);
    Ok(products)
}

fn base(
    records: &mut NativeAuthoring,
    textures: &BTreeMap<&str, RecordKey>,
    id: &str,
    product: &assets::Product,
    color: &assets::Product,
) -> Result<RecordBase, Error> {
    let texture_key =
        |texture: &assets::TextureProduct| textures[texture.asset.id.as_str()].clone();
    Ok(records.base(
        id,
        None,
        AuthoredGeometry::Mesh(product.mesh.key.clone()),
        AuthoredMaterial {
            alpha: assets::alpha(color.number),
            base_color_texture: Some(texture_key(&color.base_color)),
            normal_texture: product.normal.as_ref().map(texture_key),
            metallic_roughness_texture: product.metallic_roughness.as_ref().map(texture_key),
            ..AuthoredMaterial::default()
        },
    )?)
}

#[derive(Clone, Copy, Serialize)]
struct Route {
    west_x: f32,
    east_x: f32,
    z: f32,
}

impl Route {
    fn new(layout: TerrainLayout) -> Result<Self, Error> {
        let [columns, rows] = layout.page_counts();
        if columns < 8 || rows < 5 {
            return Err("terrain is too small for the ordinary Coastal flight route".into());
        }
        let center = |column| {
            let [min, max] = layout.page_bounds([column, rows / 2])?;
            Some([min[0].midpoint(max[0]), min[1].midpoint(max[1])])
        };
        let [west_x, z] = center(3).ok_or("missing western route page")?;
        let [east_x, _] = center(columns - 4).ok_or("missing eastern route page")?;
        Ok(Self { west_x, east_x, z })
    }

    fn zone(self, [x, _, z]: [f32; 3]) -> Option<usize> {
        let fraction = (x - self.west_x) / (self.east_x - self.west_x);
        if !(0.0..1.0).contains(&fraction) || (z - self.z).abs() > ROUTE_BAND_METERS {
            return None;
        }
        Some((fraction * ROUTE_ZONES as f32) as usize)
    }
}

fn placement(
    terrain: &Terrain,
    route: Route,
    seed: u64,
    number: u32,
    variant: u32,
    id: &str,
    base: &str,
) -> Result<Placement, Error> {
    let seed = assets::mix(seed ^ (u64::from(number) << 32) ^ u64::from(variant));
    let zone = (number / 4 + variant * 11) % ROUTE_ZONES;
    let side = if (number ^ variant).is_multiple_of(2) {
        -1.0
    } else {
        1.0
    };
    let extent = terrain
        .dimensions
        .map(|samples| (samples - 1) as f32 * terrain.spacing);
    for attempt in 0..256 {
        let random = assets::mix(seed ^ attempt);
        let [u, v] = [assets::unit(random), assets::unit(assets::mix(random))];
        let [x, z] = if (number % 4) < 2 && attempt < 64 {
            let x = route.west_x
                + (route.east_x - route.west_x) * (zone as f32 + u) / ROUTE_ZONES as f32;
            let z = route.z + side * (65.0 + v * (ROUTE_BAND_METERS - 65.0));
            [x, z]
        } else {
            [
                terrain.origin[0] + u * extent[0],
                terrain.origin[1] + v * extent[1],
            ]
        };
        if let Some(surface) = terrain.surface_at([x, z]).filter(|s| s.height > 3.0) {
            let yaw = assets::unit(assets::mix(random ^ 7)) * std::f32::consts::TAU;
            return Ok(Placement {
                id: id.into(),
                base: base.into(),
                pose: Pose {
                    translation: [x, surface.height - 0.35, z],
                    rotation: Quat::from_axis_angle(Vec3::Y, yaw).to_array(),
                },
                marker: None,
                origin: None,
            });
        }
    }
    Err(format!("could not locate dry terrain for placement {id}").into())
}

fn require_new(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} already exists", path.display()),
        )),
    }
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, Error> {
    serde_json::from_reader(BufReader::new(File::open(path)?))
        .map_err(|error| format!("{}: {error}", path.display()).into())
}

fn write_json(path: &Path, record: &impl Serialize) -> Result<(), Error> {
    let mut writer = BufWriter::new(File::create_new(path)?);
    serde_json::to_writer(&mut writer, record)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}
