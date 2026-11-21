use std::env;
use std::error::Error;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use mundus_vfs::{Mount, Vfs, publish, validate_key};
use mundus_world::{CookOptions, USER_LAYER_KEY};

mod cache;
mod mesh;
mod texture;
use cache::ProductCache;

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
    if let [command, rest @ ..] = args.as_slice()
        && command == Path::new("sun-horizon")
    {
        return sun_horizon(rest);
    }
    if let [command, source, destination] = args.as_slice()
        && command == Path::new("texture")
    {
        return texture::convert_png(source, destination);
    }
    if let [command, source, destination] = args.as_slice()
        && command == Path::new("mesh")
    {
        return mesh::convert_mesh(source, destination);
    }
    let mut loose = false;
    let mut options = CookOptions::default();
    let mut cook_args = args.as_slice();
    while let [flag, rest @ ..] = cook_args {
        if flag == Path::new("--loose") {
            loose = true;
        } else if flag == Path::new("--placement-pages") {
            options.placement_pages = true;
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
                "       mundus-cook --loose [--placement-pages] <source-loose> <fresh-loose-destination> [user-layer]\n",
                "       mundus-cook texture <source.png> <destination.rgba8>\n",
                "       mundus-cook mesh <source.json> <new-output-directory>",
            )
            .into());
        }
    };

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

    let read = |key: &str| match (key, &user) {
        (USER_LAYER_KEY, Some(user)) => user.read(key),
        _ => base.read(key),
    };
    let write = |key: &str, bytes: &[u8]| staged_file(stage.path(), key)?.write_all(bytes);
    let copy = |key: &str, len| base.copy_exact_to(key, len, &mut staged_file(stage.path(), key)?);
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
        let mut cache = ProductCache::open(destination.join(".cook-cache"))?;
        options.cook_cached_to(read, write, copy, |product, key, compile| {
            cache.product(product, key, compile)
        })?;
        let cook_time = start.elapsed();

        let staged = Vfs::new(vec![Mount::loose(stage.path())?]);
        let start = Instant::now();
        let stats = publish(&staged, destination)?;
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
    }
    Ok(())
}

/// A derivative pack contains one independently resumable terrain region.
fn sun_horizon(args: &[PathBuf]) -> Result<(), Box<dyn Error>> {
    let [output, space, x, z, width, bytes, first, overlays @ ..] = args else {
        return Err("usage: mundus-cook sun-horizon FRESH_PACK SPACE PAGE_X PAGE_Z BIN_METERS TABLE_BYTES SOURCE_PACK [OVERLAY_PACK ...]".into());
    };
    if output.exists() {
        return Err("sun horizon output pack already exists".into());
    }
    let text = |p: &Path| {
        p.to_str()
            .ok_or("non-Unicode horizon argument")
            .map(str::to_owned)
    };
    let space = text(space)?;
    let coord = [text(x)?.parse()?, text(z)?.parse()?];
    let mounts = std::iter::once(first)
        .chain(overlays)
        .map(|p| Mount::packed(p))
        .collect::<io::Result<_>>()?;
    let start = Instant::now();
    let record = mundus_world::sun_horizon::bake(
        &Vfs::new(mounts),
        &space,
        coord,
        text(width)?.parse()?,
        text(bytes)?.parse()?,
    )?;
    let encoded = record.to_bytes()?;
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let stage = tempfile::tempdir_in(parent)?;
    let loose = stage.path().join("loose");
    let key = mundus_world::sun_horizon::SunHorizon::key(&space, coord);
    let path = loose.join(&key);
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(path, &encoded)?;
    let packed = stage.path().join("packed");
    publish(&Vfs::new(vec![Mount::loose(&loose)?]), &packed)?;
    fs::rename(packed, output)?;
    println!(
        "sun horizon {key} intervals_per_face={} record_bytes={} bake_ms={:.3}",
        record.heights[0].len(),
        encoded.len(),
        start.elapsed().as_secs_f64() * 1000.
    );
    Ok(())
}

fn require_fresh_destination(destination: &Path) -> io::Result<()> {
    match fs::symlink_metadata(destination) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "loose destination already exists: {}",
                destination.display()
            ),
        )),
    }
}

fn staged_file(directory: &Path, key: &str) -> io::Result<File> {
    validate_key(key)?;
    let path = directory.join(key);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    OpenOptions::new().write(true).create_new(true).open(path)
}
