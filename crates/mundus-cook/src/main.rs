use std::cell::RefCell;
use std::env;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

use mundus_cook::cache::ProductCache;
use mundus_cook::mesh;
use mundus_cook::records;
use mundus_cook::source_provenance::{self, AuthoringProvenance};
use mundus_cook::staged_file;
use mundus_vfs::{Mount, ResourceFingerprint, Vfs, publish};
use mundus_world::hlod::HlodNode;
use mundus_world::hlod::forest_geometry::far_forest_level;
use mundus_world::records_native::SurfaceTable;
use mundus_world::{
    CookOptions, PackedPlacementStartup, USER_LAYER_KEY, WORLD_INDEX_KEY, WorldError, WorldIndex,
};

mod forest_canopy_command;
mod forest_visual_command;
mod forest_world;
mod hlod_command;
mod records_command;
mod sun_horizon;
use mundus_cook::texture;
use mundus_world::TextureFormat;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("mundus-cook: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let args: Vec<PathBuf> = env::args_os().skip(1).map(PathBuf::from).collect();
    if let [command, rest @ ..] = args.as_slice() {
        if records_command::handles(command) {
            return records_command::run(command, rest);
        }
        if command == Path::new("records-pack") {
            let [source, destination] = rest else {
                return Err(
                    "usage: mundus-cook records-pack <manifest-file | source-dir> <destination-pack>".into(),
                );
            };
            return pack_records_overlay(source, destination);
        }
        if command == Path::new("shadow-geometry") {
            let [output, source, overlays @ ..] = rest else {
                return Err("usage: mundus-cook shadow-geometry <private-pack> <source-pack> [overlay-pack ...]".into());
            };
            let roots: Vec<_> = std::iter::once(source).chain(overlays).cloned().collect();
            let receipt =
                mesh::shadow::prewarm(output, &roots, || true).map_err(|e| e as Box<dyn Error>)?;
            println!("Shadow geometry {receipt:?}");
            return Ok(());
        }
        if command == Path::new("hlod") {
            return hlod_command::run(rest);
        }
        if command == Path::new("forest-lods") {
            return mesh::forest_lods::run(rest);
        }
        if command == Path::new("forest-canopy") {
            return forest_canopy_command::run(rest);
        }
        if command == Path::new("forest-visual") {
            return forest_visual_command::run(rest);
        }
        if command == Path::new("sun-horizon") {
            return sun_horizon::run(rest, false);
        }
        if command == Path::new("sun-horizon-batch") {
            return sun_horizon::run(rest, true);
        }
    }
    if let [command, source, destination] = args.as_slice()
        && command == Path::new("texture")
    {
        return texture::convert_png(source, destination, TextureFormat::BaseColorSrgb);
    }
    if let [command, format, source, destination] = args.as_slice()
        && command == Path::new("texture")
    {
        let format = serde_json::from_value(serde_json::Value::String(
            format.to_str().ok_or("invalid texture format")?.to_owned(),
        ))?;
        return texture::convert_png(source, destination, format);
    }
    if let [command, source, destination] = args.as_slice()
        && command == Path::new("mesh")
    {
        return mesh::convert_mesh(source, destination);
    }
    run_world(&args, None, None)
}

struct InstalledCatalog {
    records: mundus_records::storage::RecordStore,
    asset_paths: Vec<PathBuf>,
}
fn run_world(
    args: &[PathBuf],
    cache_root: Option<&Path>,
    installed_catalog: Option<InstalledCatalog>,
) -> Result<(), Box<dyn Error>> {
    let mut loose = false;
    let mut capture_source = false;
    let mut overlays = Vec::new();
    let mut options = CookOptions::default();
    let mut cook_args = args;
    while let [flag, rest @ ..] = cook_args {
        if flag == Path::new("--loose") {
            loose = true;
        } else if flag == Path::new("--placement-pages") {
            options.placement_pages = true;
        } else if flag == Path::new("--authoring-provenance") {
            capture_source = true;
        } else if flag == Path::new("--overlay") || flag == Path::new("--records-overlay") {
            let [path, rest @ ..] = rest else {
                return Err(
                    format!("{} requires a source directory or pack", flag.display()).into(),
                );
            };
            overlays.push((path, flag == Path::new("--overlay")));
            cook_args = rest;
            continue;
        } else {
            break;
        }
        cook_args = rest;
    }
    let (source, destination, user_layer) = match cook_args {
        [source, destination] => (source, destination, None),
        [source, destination, user_layer] => (source, destination, Some(user_layer)),
        _ => {
            return Err(concat!(
                "usage: mundus-cook [--placement-pages] [--overlay source]... [--records-overlay source]... <source-loose> <destination-pack> [user-layer]\n",
                "       mundus-cook --placement-pages --authoring-provenance <source-loose> <editor-base-pack>\n",
                "       mundus-cook --loose [--placement-pages] <source-loose> <fresh-loose-destination> [user-layer]\n",
                "       mundus-cook records-pack <manifest-file | source-dir> <destination-pack>\n",
                "       mundus-cook texture [base_color_srgb|normal_xy|metallic_roughness] <source.png> <destination>\n",
                "       mundus-cook mesh <source.json> <new-output-directory>\n",
                "       mundus-cook shadow-geometry <private-pack> <source-pack> [overlay-pack ...]\n",
                "       mundus-cook forest-lods <new-pack> <recipe-key> <source-pack> [overlay-pack ...]\n",
                "       mundus-cook forest-canopy [--node <width> <x> <z>] [--hlod-cache] <output> <source-pack> [overlay-pack ...]\n",
                "       mundus-cook forest-visual [--catalogue-only] [--node <width> <x> <z>] <output-pack> <source-pack> [overlay-pack ...]\n",
                "       mundus-cook hlod [--recipe-root <loose-dir>] <derived-pack> <recipe-key> <source-pack> [overlay-pack ...]\n",
                "Records precedence before dependency ordering: world and --overlay mounts, then --records-overlay mounts, then the writable package. Each group preserves its argument order.",
            )
            .into());
        }
    };
    if capture_source
        && (loose || !options.placement_pages || user_layer.is_some() || !overlays.is_empty())
    {
        return Err(
            "--authoring-provenance requires an unedited packed --placement-pages cook".into(),
        );
    }

    let mut mounts = vec![Mount::loose(source)?];
    let mut records_only = Vec::new();
    for (path, mounts_world) in &overlays {
        let mount = open_overlay(path)?;
        if *mounts_world {
            mounts.push(mount);
        } else {
            records_only.push(mount);
        }
    }
    // Match the Viewer profile: world mounts first, then records-only mounts,
    // regardless of the positions of the two flags relative to each other.
    let mut record_mounts = mounts.clone();
    record_mounts.extend(records_only);
    let base = Vfs::new(mounts);
    match base.read(USER_LAYER_KEY) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
        Ok(_) => {
            return Err("the authoring source must keep edits in a separate user layer".into());
        }
    }
    let user = user_layer
        .map(|layer| {
            let mount = Mount::loose(layer)?;
            record_mounts.push(mount.clone());
            Ok::<_, io::Error>(Vfs::new(vec![mount]))
        })
        .transpose()?;
    let stage_parent = if loose {
        require_fresh_destination(destination)?;
        destination
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
    } else {
        destination.as_path()
    };
    fs::create_dir_all(stage_parent)?;
    let stage = tempfile::Builder::new()
        .prefix(".cook-")
        .tempdir_in(stage_parent)?;

    let provenance = capture_source.then(|| RefCell::new(AuthoringProvenance::new()));
    let read = |key: &str| {
        let bytes = match (key, &user) {
            (USER_LAYER_KEY, Some(user)) => user.read(key),
            (PackedPlacementStartup::KEY, _) => PackedPlacementStartup::read_bytes(&base),
            _ => base.read(key),
        }?;
        if let Some(provenance) = &provenance {
            provenance.borrow_mut().observe_record(key, &bytes);
        }
        Ok(bytes)
    };
    let write = |key: &str, bytes: &[u8]| staged_file(stage.path(), key)?.write_all(bytes);
    let copy = |key: &str, len| {
        let mut output = staged_file(stage.path(), key)?;
        if let Some(provenance) = &provenance {
            let mut writer = SourcePayload {
                output: &mut output,
                hash: blake3::Hasher::new(),
            };
            base.copy_exact_to(key, len, &mut writer)?;
            provenance.borrow_mut().observe_asset(
                key,
                ResourceFingerprint {
                    len,
                    digest: *writer.hash.finalize().as_bytes(),
                },
            );
            Ok(())
        } else {
            base.copy_exact_to(key, len, &mut output)
        }
    };
    let start = Instant::now();
    let records_vfs = Vfs::new(record_mounts);
    let installed_asset_paths = installed_catalog
        .as_ref()
        .map(|catalog| catalog.asset_paths.clone());
    let effective_assets = installed_asset_paths
        .as_deref()
        .map(|paths| cook_asset_mounts(paths, destination, source))
        .transpose()?;
    let catalog = if cache_root.is_some() {
        installed_catalog.map(|catalog| (catalog.records.registry().clone(), catalog.records))
    } else {
        let seed = records::registry()?;
        mundus_records::storage::RecordStore::open_for_cooking(&records_vfs, &seed)?
            .map(|store| (store.registry().clone(), store))
    };
    let product_cache = cache_root
        .map(Path::to_owned)
        .unwrap_or_else(|| destination.join(".cook-cache"));
    let surface_cache = (!loose).then(|| {
        cache_root.and_then(Path::parent).map_or_else(
            || product_cache.join("records-surfaces"),
            |parent| parent.join("RecordsSurfaces"),
        )
    });
    let mut prepared = None;
    let project = |world: &Arc<WorldIndex>| {
        let Some((registry, store)) = &catalog else {
            if world.record_bases.is_empty() {
                return Ok(Arc::clone(world));
            }
            return Err(WorldError::Invalid(format!(
                "world {} requires an accepted Records profile for record_bases",
                world.id
            )));
        };
        let native = records::prepare_surfaces(
            effective_assets.as_ref().unwrap_or(&base),
            world,
            store,
            registry,
            surface_cache.as_deref(),
        )
        .map_err(|source| WorldError::Io {
            key: WORLD_INDEX_KEY.to_owned(),
            source,
        })?;
        let effective = native.table.project_world(world);
        prepared = Some(native);
        Ok(effective)
    };
    let stage_records = |prepared| {
        let assets = match &installed_asset_paths {
            Some(paths) => cook_asset_mounts(paths, destination, stage.path())?,
            None => Vfs::new(vec![Mount::loose(stage.path())?]),
        };
        stage_records(
            stage.path(),
            &assets,
            catalog.as_ref(),
            prepared,
            surface_cache.as_deref(),
            installed_asset_paths.is_none(),
        )
    };
    if loose {
        options.cook_to_with_projection(read, write, copy, project)?;
        stage_vegetation(
            stage.path(),
            None,
            prepared.as_ref().map(|native| &native.table),
        )?;
        stage_records(prepared)?;
        require_fresh_destination(destination)?;
        fs::rename(stage.path(), destination)?;
        println!(
            "Prepared and published loose records in {:.3} s.",
            start.elapsed().as_secs_f64()
        );
    } else {
        let forest = options.placement_pages
            && forest_world::stage_settings(&base, stage.path(), provenance.as_ref())?;
        let mut cache = ProductCache::open(product_cache.clone())?;
        options.cook_cached_to_with_projection(
            read,
            write,
            copy,
            |product, key, compile| cache.product(product, key, compile),
            project,
        )?;
        let vegetation = stage_vegetation(
            stage.path(),
            Some(&mut cache),
            prepared.as_ref().map(|native| &native.table),
        )?;
        stage_records(prepared)?;
        if let Some(provenance) = provenance {
            let mut provenance = provenance.into_inner();
            for (key, fingerprint) in vegetation.assets {
                provenance.observe_derived_asset(&key, fingerprint);
            }
            if let Some(index) = vegetation.index {
                provenance.observe_cooked_index(index);
            }
            staged_file(stage.path(), source_provenance::KEY)?
                .write_all(&provenance.to_bytes()?)?;
        }
        let cook_time = start.elapsed();

        let staged = Vfs::new(vec![Mount::loose(stage.path())?]);
        let start = Instant::now();
        let stats = if forest {
            forest_world::publish_world(staged, destination)?
        } else {
            publish(&staged, destination)?
        };
        println!(
            "Prepared records in {:.3} s and published in {:.3} s. Scene products built={} reused={}. Terrain page products built={} reused={}. Terrain tile products built={} reused={}. Vegetation LOD products built={} reused={}. {stats:?}",
            cook_time.as_secs_f64(),
            start.elapsed().as_secs_f64(),
            cache.scenes.built,
            cache.scenes.reused,
            cache.terrain_pages.built,
            cache.terrain_pages.reused,
            cache.terrain_tiles.built,
            cache.terrain_tiles.reused,
            cache.vegetation_lods.built,
            cache.vegetation_lods.reused,
        );
        // The optional acceleration store has its own atomic publication. The base
        // remains usable if the process exits here, or the cache volume is full.
        if cache_root.is_some() {
            return Ok(());
        }
        let shadow = mesh::shadow::ShadowCache::beside(destination).and_then(|output| {
            let authoring_inputs = std::iter::once(source.as_path())
                .chain(user_layer.map(PathBuf::as_path))
                .chain(overlays.iter().map(|(path, _)| path.as_path()));
            let output = mundus_cook::hlod::dedicated_output(&output, authoring_inputs)?;
            mesh::shadow::prewarm(&output, std::slice::from_ref(destination), || true)
        });
        match shadow {
            Ok(receipt) => println!("Shadow geometry {receipt:?}"),
            Err(error) => eprintln!(
                "Published base world. Optional shadow geometry prewarm deferred: {error}"
            ),
        }
    }
    Ok(())
}

fn cook_asset_mounts(paths: &[PathBuf], destination: &Path, loose: &Path) -> io::Result<Vfs> {
    paths
        .iter()
        .map(|path| {
            if path == destination {
                Mount::loose(loose)
            } else {
                Mount::packed(path)
            }
        })
        .collect::<io::Result<Vec<_>>>()
        .map(Vfs::new)
}

fn stage_records(
    stage: &Path,
    assets: &Vfs,
    catalog: Option<&(
        mundus_records::Registry,
        mundus_records::storage::RecordStore,
    )>,
    prepared: Option<records::PreparedSurfaces>,
    cache: Option<&Path>,
    embed_profile: bool,
) -> Result<(), Box<dyn Error>> {
    let Some((registry, store)) = catalog else {
        return Ok(());
    };
    let staged = Vfs::new(vec![Mount::loose(stage)?]);
    let world = WorldIndex::from_bytes(&staged.read(WORLD_INDEX_KEY)?)?;
    let prepared = match prepared {
        Some(prepared) if prepared.matches(assets, &world, store, registry)? => prepared,
        _ => records::prepare_surfaces(assets, &world, store, registry, cache)?,
    };
    println!(
        "Native surface product {:?}, {} texture inputs, {} product bytes.",
        prepared.status,
        prepared.texture_count,
        prepared.product_bytes(),
    );
    if embed_profile {
        store.stage(registry, stage)?;
    }
    prepared.stage(stage)?;
    Ok(())
}

fn open_overlay(path: &Path) -> io::Result<Mount> {
    match Mount::packed(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Mount::loose(path),
        result => result,
    }
}

fn pack_records_overlay(source: &Path, destination: &Path) -> Result<(), Box<dyn Error>> {
    let output = mundus_cook::hlod::resolve_output_path(destination)?;
    mundus_cook::hlod::check_disjoint_authored_roots(&output, [source], "records overlay")?;
    let stage = tempfile::Builder::new()
        .prefix(".records-overlay-")
        .tempdir_in(
            output
                .parent()
                .ok_or("records overlay needs an output parent")?,
        )?;
    let registry = records::registry()?;
    if source.metadata()?.is_file() {
        let parent = source
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let name = source
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("records manifest filename must be UTF-8")?;
        let vfs = Vfs::new(vec![Mount::loose(parent)?]);
        mundus_records::storage::stage_overlay_document(&vfs, name, &registry, stage.path())?;
    } else {
        let vfs = Vfs::new(vec![Mount::loose(source)?]);
        mundus_records::storage::stage_overlay(&vfs, &registry, stage.path())?;
    }
    let stats = publish(&Vfs::new(vec![Mount::loose(stage.path())?]), &output)?;
    println!("Published records overlay. {stats:?}");
    Ok(())
}

fn stage_vegetation(
    stage: &Path,
    cache: Option<&mut ProductCache>,
    surfaces: Option<&SurfaceTable>,
) -> Result<mesh::vegetation::Prepared, Box<dyn Error>> {
    let source = Vfs::new(vec![Mount::loose(stage)?]);
    let authored_index = source.read(mundus_world::WORLD_INDEX_KEY)?;
    let mut world = mundus_world::WorldIndex::from_bytes(&authored_index)?;
    let output = tempfile::Builder::new()
        .prefix(".vegetation-")
        .tempdir_in(stage.parent().ok_or("expected a cook staging parent")?)?;
    let prepared = mesh::vegetation::prepare_with_surfaces(
        &source,
        &mut world,
        output.path(),
        cache,
        surfaces,
    )?;
    if let Some(index) = prepared.index {
        fit_cooked_world_grants(stage, authored_index.len() as u64, index.len)?;
        let products = Vfs::new(vec![Mount::loose(output.path())?]);
        for key in products.keys()? {
            let destination = stage.join(&key);
            fs::create_dir_all(destination.parent().expect("path inside stage"))?;
            fs::copy(output.path().join(key), destination)?;
        }
        println!(
            "Vegetation LODs for {} bases: {} trimmed, {} opaque",
            prepared.bases, prepared.trimmed, prepared.opaque
        );
    }
    Ok(prepared)
}

fn fit_cooked_world_grants(
    stage: &Path,
    source_bytes: u64,
    cooked_bytes: u64,
) -> Result<(), Box<dyn Error>> {
    // Preserve each budget for the input records, adding only the measured
    // index overhead generated by this cook.
    for (key, field) in [
        (PackedPlacementStartup::KEY, "/budget/world_bytes"),
        (forest_world::RECIPE_KEY, "/limits/world_bytes"),
    ] {
        let path = stage.join(key);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let mut policy: serde_json::Value = serde_json::from_slice(&bytes)?;
        let limit = policy
            .pointer_mut(field)
            .ok_or("missing world metadata grant")?;
        let granted = limit.as_u64().ok_or("invalid world metadata grant")?;
        if source_bytes <= granted && cooked_bytes > granted {
            *limit = cooked_bytes.into();
            fs::write(path, serde_json::to_vec(&policy)?)?;
        }
    }
    Ok(())
}

struct SourcePayload<'a> {
    output: &'a mut File,
    hash: blake3::Hasher,
}

impl Write for SourcePayload<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let len = self.output.write(bytes)?;
        self.hash.update(&bytes[..len]);
        Ok(len)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

fn require_fresh_destination(destination: &Path) -> io::Result<()> {
    match fs::symlink_metadata(destination) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("destination already exists: {}", destination.display()),
        )),
    }
}

fn parse_forest_node(
    args: &mut &[PathBuf],
    usage: &'static str,
    invalid_width: &'static str,
) -> Result<Option<HlodNode>, Box<dyn Error>> {
    match *args {
        [flag, width, x, z, rest @ ..] if flag == Path::new("--node") => {
            let width = width.to_str().ok_or(usage)?.parse()?;
            let level = far_forest_level(width).ok_or(invalid_width)?;
            let node = HlodNode::new(
                level,
                [
                    x.to_str().ok_or(usage)?.parse()?,
                    z.to_str().ok_or(usage)?.parse()?,
                ],
            )?;
            *args = rest;
            Ok(Some(node))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forest_node_option_accepts_signed_grid_coordinates_and_leaves_later_arguments() {
        let args = ["--node", "512", "-3", "7", "--hlod-cache", "output"].map(PathBuf::from);
        let mut remaining = args.as_slice();
        let node = parse_forest_node(&mut remaining, "usage", "invalid width")
            .unwrap()
            .unwrap();
        assert_eq!(node.level().width_meters(), 512);
        assert_eq!(node.xz(), [-3, 7]);
        assert_eq!(remaining, &args[4..]);
        let node = parse_forest_node(&mut remaining, "usage", "invalid width").unwrap();
        assert!(node.is_none());
        assert_eq!(remaining, &args[4..]);
    }

    #[test]
    fn forest_node_option_rejects_leaf_width_with_the_command_diagnostic() {
        let args = ["--node", "128", "0", "0"].map(PathBuf::from);
        let mut remaining = args.as_slice();
        let error = parse_forest_node(&mut remaining, "usage", "invalid width").unwrap_err();
        assert_eq!(error.to_string(), "invalid width");
        assert_eq!(remaining, args);
    }
}
