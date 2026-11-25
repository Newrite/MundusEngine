use std::cell::RefCell;
use std::env;
use std::error::Error;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use mundus_cook::mesh;
use mundus_cook::source_provenance::{self, AuthoringProvenance};
use mundus_cook::staged_file;
use mundus_vfs::{Mount, ResourceFingerprint, Vfs, publish};
use mundus_world::{CookOptions, PackedPlacementStartup, USER_LAYER_KEY};

mod cache;
mod forest_canopy_command;
mod forest_world;
mod hlod_command;
mod sun_horizon;
use cache::ProductCache;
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
    let mut loose = false;
    let mut capture_source = false;
    let mut options = CookOptions::default();
    let mut cook_args = args.as_slice();
    while let [flag, rest @ ..] = cook_args {
        if flag == Path::new("--loose") {
            loose = true;
        } else if flag == Path::new("--placement-pages") {
            options.placement_pages = true;
        } else if flag == Path::new("--authoring-provenance") {
            capture_source = true;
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
                "usage: mundus-cook [--placement-pages] <source-loose> <destination-pack> [user-layer]\n",
                "       mundus-cook --placement-pages --authoring-provenance <source-loose> <editor-base-pack>\n",
                "       mundus-cook --loose [--placement-pages] <source-loose> <fresh-loose-destination> [user-layer]\n",
                "       mundus-cook texture [base_color_srgb|normal_xy|metallic_roughness] <source.png> <destination>\n",
                "       mundus-cook mesh <source.json> <new-output-directory>\n",
                "       mundus-cook shadow-geometry <private-pack> <source-pack> [overlay-pack ...]\n",
                "       mundus-cook forest-lods <new-pack> <recipe-key> <source-pack> [overlay-pack ...]\n",
                "       mundus-cook forest-canopy [--node <width> <x> <z>] <private-pack> <source-pack> [overlay-pack ...]\n",
                "       mundus-cook hlod [--recipe-root <loose-dir>] <derived-pack> <recipe-key> <source-pack> [overlay-pack ...]",
            )
            .into());
        }
    };
    if capture_source && (loose || !options.placement_pages || user_layer.is_some()) {
        return Err(
            "--authoring-provenance requires an unedited packed --placement-pages cook".into(),
        );
    }

    let base = Vfs::new(vec![Mount::loose(source)?]);
    match base.read(USER_LAYER_KEY) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
        Ok(_) => {
            return Err("the authoring source must keep edits in a separate user layer".into());
        }
    }
    let user = user_layer
        .map(|layer| Mount::loose(layer).map(|mount| Vfs::new(vec![mount])))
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
    if loose {
        options.cook_to(read, write, copy)?;
        require_fresh_destination(destination)?;
        fs::rename(stage.path(), destination)?;
        println!(
            "Prepared and published loose records in {:.3} s.",
            start.elapsed().as_secs_f64()
        );
    } else {
        let forest = options.placement_pages
            && forest_world::stage_settings(&base, stage.path(), provenance.as_ref())?;
        let mut cache = ProductCache::open(destination.join(".cook-cache"))?;
        options.cook_cached_to(read, write, copy, |product, key, compile| {
            cache.product(product, key, compile)
        })?;
        if let Some(provenance) = provenance {
            staged_file(stage.path(), source_provenance::KEY)?
                .write_all(&provenance.into_inner().to_bytes()?)?;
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
            "Prepared records in {:.3} s and published in {:.3} s. Scene products built={} reused={}. Terrain page products built={} reused={}. Terrain tile products built={} reused={}. {stats:?}",
            cook_time.as_secs_f64(),
            start.elapsed().as_secs_f64(),
            cache.scenes.built,
            cache.scenes.reused,
            cache.terrain_pages.built,
            cache.terrain_pages.reused,
            cache.terrain_tiles.built,
            cache.terrain_tiles.reused,
        );
        // The optional acceleration store has its own atomic publication. The base
        // remains usable if the process exits here, or the cache volume is full.
        let shadow = mesh::shadow::ShadowCache::beside(destination).and_then(|output| {
            let authoring_inputs =
                std::iter::once(source.as_path()).chain(user_layer.map(PathBuf::as_path));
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
