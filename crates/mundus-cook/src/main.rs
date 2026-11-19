use std::env;
use std::error::Error;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use mundus_vfs::{Mount, Vfs, publish, validate_key};
use mundus_world::cook_cached_to;

mod cache;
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
    let (source, destination, user_layer) = match args.as_slice() {
        [source, destination] => (source, destination, None),
        [source, destination, user_layer] => (source, destination, Some(user_layer)),
        _ => {
            return Err("usage: mundus-cook <source-loose> <destination-pack> [user-layer]".into());
        }
    };

    let mut mounts = vec![Mount::loose(source)?];
    if let Some(layer) = user_layer {
        mounts.push(Mount::loose(layer)?);
    }
    let source = Vfs::new(mounts);
    fs::create_dir_all(destination)?;
    let stage = tempfile::Builder::new()
        .prefix(".cook-")
        .tempdir_in(destination)?;
    let mut cache = SceneCache::open(destination.join(".cook-cache"))?;

    let start = Instant::now();
    cook_cached_to(
        |key| source.read(key),
        |key, bytes| stage_record(stage.path(), key, bytes),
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

fn stage_record(directory: &Path, key: &str, bytes: &[u8]) -> io::Result<()> {
    validate_key(key)?;
    let path = directory.join(key);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?
        .write_all(bytes)
}
