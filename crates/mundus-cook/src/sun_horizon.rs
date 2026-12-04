use mundus_vfs::{Mount, Vfs, publish};
use mundus_world::{
    WORLD_INDEX_KEY, WorldIndex,
    sun_horizon::{SunHorizon, SunHorizonSource},
};
use std::{
    error::Error,
    fs::{self, File},
    io::{self, BufReader},
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

const SINGLE: &str = "usage: mundus-cook sun-horizon FRESH_PACK SPACE PAGE_X PAGE_Z BIN_METERS TABLE_BYTES SOURCE_PACK [OVERLAY_PACK ...]";
const BATCH: &str = "usage: mundus-cook sun-horizon-batch FRESH_PACK SPACE PAGES.json BIN_METERS TABLE_BYTES SOURCE_PACK [OVERLAY_PACK ...]";

fn text(path: &Path) -> Result<&str, &'static str> {
    path.to_str().ok_or("non-Unicode horizon argument")
}

fn read_coords(path: &Path) -> Result<Vec<[u32; 2]>, Box<dyn Error>> {
    let mut coords: Vec<[u32; 2]> = serde_json::from_reader(BufReader::new(File::open(path)?))?;
    if coords.is_empty() {
        return Err("sun horizon batch needs at least one coordinate".into());
    }
    coords.sort_unstable();
    coords.dedup();
    Ok(coords)
}

pub(super) fn run(args: &[PathBuf], batch: bool) -> Result<(), Box<dyn Error>> {
    let usage = if batch { BATCH } else { SINGLE };
    let [output, space, args @ ..] = args else {
        return Err(usage.into());
    };
    super::require_fresh_destination(output)?;
    let (coords, args) = if batch {
        let [manifest, rest @ ..] = args else {
            return Err(usage.into());
        };
        (read_coords(manifest)?, rest)
    } else {
        let [x, z, rest @ ..] = args else {
            return Err(usage.into());
        };
        (vec![[text(x)?.parse()?, text(z)?.parse()?]], rest)
    };
    let [width, bytes, packs @ ..] = args else {
        return Err(usage.into());
    };
    if packs.is_empty() {
        return Err(usage.into());
    }
    let space = text(space)?;
    let width = text(width)?.parse()?;
    let bytes = text(bytes)?.parse()?;
    let start = Instant::now();
    let mounts = packs
        .iter()
        .map(|p| Mount::packed(p))
        .collect::<io::Result<_>>()?;
    let vfs = Vfs::new(mounts);
    let header = Arc::new(WorldIndex::from_bytes(&vfs.read(WORLD_INDEX_KEY)?)?);
    let world = mundus_cook::records::cooked_world_view(&vfs, &header)?;
    let mut source = SunHorizonSource::new(&vfs, world, space)?;
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let stage = tempfile::tempdir_in(parent)?;
    let loose = stage.path().join("loose");
    for &coord in &coords {
        let page_start = Instant::now();
        let record = source.bake(coord, width, bytes)?;
        let key = SunHorizon::key(space, coord);
        let encoded = record.to_bytes()?;
        let path = loose.join(&key);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, &encoded)?;
        println!(
            "sun horizon {key} intervals_per_face={} record_bytes={} bake_ms={:.3}",
            record.heights[0].len(),
            encoded.len(),
            page_start.elapsed().as_secs_f64() * 1000.
        );
    }
    let packed = stage.path().join("packed");
    publish(&Vfs::new(vec![Mount::loose(&loose)?]), &packed)?;
    fs::rename(packed, output)?;
    println!(
        "published sun horizon pages={} total_ms={:.3}",
        coords.len(),
        start.elapsed().as_secs_f64() * 1000.
    );
    Ok(())
}
