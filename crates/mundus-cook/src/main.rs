use std::env;
use std::error::Error;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use mundus_vfs::{Mount, Vfs, publish, validate_key};
use mundus_world::{USER_LAYER_KEY, cook_cached_to};

mod cache;
mod mesh;
mod texture;
use cache::SceneCache;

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
    let (source, destination, user_layer) = match args.as_slice() {
        [source, destination] => (source, destination, None),
        [source, destination, user_layer] => (source, destination, Some(user_layer)),
        _ => {
            return Err(concat!(
                "usage: mundus-cook <source-loose> <destination-pack> [user-layer]\n",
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
    fs::create_dir_all(destination)?;
    let stage = tempfile::Builder::new()
        .prefix(".cook-")
        .tempdir_in(destination)?;
    let mut cache = SceneCache::open(destination.join(".cook-cache"))?;

    let start = Instant::now();
    cook_cached_to(
        |key| match (key, &user) {
            (USER_LAYER_KEY, Some(user)) => user.read(key),
            _ => base.read(key),
        },
        |key, bytes| staged_file(stage.path(), key)?.write_all(bytes),
        |key, bytes| base.copy_exact_to(key, bytes, &mut staged_file(stage.path(), key)?),
        |key, compile| cache.product(key, compile),
    )?;
    let cook_time = start.elapsed();

    let staged = Vfs::new(vec![Mount::loose(stage.path())?]);
    let start = Instant::now();
    let stats = publish(&staged, destination)?;
    println!(
        "Prepared records in {:.3} s and published in {:.3} s. Scene products built={} reused={}. {stats:?}",
        cook_time.as_secs_f64(),
        start.elapsed().as_secs_f64(),
        cache.built,
        cache.reused,
    );
    Ok(())
}

fn staged_file(directory: &Path, key: &str) -> io::Result<File> {
    validate_key(key)?;
    let path = directory.join(key);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    OpenOptions::new().write(true).create_new(true).open(path)
}
